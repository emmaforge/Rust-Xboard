import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { Dices, Eye, EyeOff, KeyRound, Plus, Sparkles, X } from 'lucide-react';
import { useEffect, useId, useRef, useState } from 'react';
import { useForm, useFieldArray, useWatch } from 'react-hook-form';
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
import { useMutexPending, type ActionMutex } from '@/lib/use-action-mutex';
import { useWriteLock } from '@/lib/use-write-lock';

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
  // Round-21 C21-P2-1 (`round21_stock_enum_preserve`): a stored
  // type outside the supported list (naive / unknown) must echo
  // back verbatim, never silently become vless. The selector
  // only offers the supported ten plus the stored value as an
  // extra option; serialize keeps protocol_settings verbatim
  // for an unsupported type (see serializeProtocolSettings).
  serverType: z.string().trim().min(1),
  name: z.string().trim().min(1, t('nodeForm.k004')),
  code: z.string().trim(),
  host: z.string().trim().min(1, t('nodeForm.k005')),
  port: z.string().trim().min(1, t('nodeForm.k006')),
  serverPort: z.coerce.number<number>().int().min(1, t('nodeForm.k007')).max(65535),
  // Round-14 C14-P2-9: rate is a strict positive decimal
  // ('abc'/'-1'/'0'/'1e3' never reach the backend).
  // Round-23 C23-P2-1 (`round23_nodeform_top_exact`): exact
  // four-decimal rate from rate_bps; stored 0 / negative
  // values echo with sign and do not block a rename.
  // Round-25 (`round25_nodeform_field_restore`): no
  // frontend magnitude cap -- a stored rate beyond
  // +/-1000x blocked even a rename here, while the
  // backend equal-value rule preserves it and loud-
  // rejects any NEW out-of-range rate.
  rate: z
    .string()
    .trim()
    .regex(/^-?\d+(\.\d{1,4})?$/, t('nodeForm.k008')),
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
  // Round-21 (`round21_stock_enum_preserve`): stored enum values
  // outside the offered list echo verbatim (extra option).
  tcpHeaderType: z.string(),
  tcpHttpHost: z.string(),
  tcpHttpPath: z.string(),
  tcpHttpMethod: z.string(),
  tcpHttpVersion: z.string(),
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
  // Round-17 C17-P2-3 (`round17_coerce_port_range`): empty
  // coerces to 0 and must fail loudly, never save silently.
  realityServerPort: z.coerce.number<number>().int().min(1).max(65535),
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
  // Round-17 C17-P2-3: 0 is a valid explicit value here;
  // empty text coerces to 0 and the inputs show placeholder
  // "0" so that is explicit, not silent.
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

  // Multiplex (VMess / VLESS / Trojan / AnyTLS) — original
  // `multiplex` block. Round-4 T2: for AnyTLS only enabled +
  // max_streams exist (RsNode server-side stream cap); subscriptions
  // never carry smux/multiplex for AnyTLS and Brutal is not offered.
  // Mieru multiplexes natively and neither the
  // node config nor the subscription renderers carry sing-mux
  // for it, so it is not offered there.
  muxEnabled: z.boolean(),
  muxProtocol: z.string(),
  muxMaxConnections: z.coerce.number<number>().int().min(0).max(1024),
  muxMinStreams: z.coerce.number<number>().int().min(0).max(65535),
  muxMaxStreams: z.coerce.number<number>().int().min(0).max(65535),
  muxPadding: z.boolean(),
  // Round-26 C26-P2-1 (`round26_mux_unknown_delete`): explicit
  // admin action to drop stored unknown/brutal multiplex keys
  // (backend loud-rejects them; previously no deletion road).
  muxDropUnknownKeys: z.boolean(),

  // TLS certificate (top-level `cert_config`, original `cert_mode` values:
  // none / self / http / dns / file / content). Issuance + renewal live in
  // xbnode (certmagic); the panel only stores the config and forwards it.
  // `dns_env` is a MAP in xbnode (`map[string]string`), never a string.
  certMode: z.string(),
  certDomain: z.string(),
  certEmail: z.string(),
  // Round-17 C17-P2-3: empty used to coerce to 0 and the
  // serializer silently fell back to 80.
  certHttpPort: z.coerce.number<number>().int().min(1).max(65535),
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

// C7-P2-6: min<=max streams; AnyTLS max_streams <= 1024.
const nodeFormSchemaRefined = nodeFormSchema.superRefine((v, ctx) => {
  if (v.muxMinStreams > 0 && v.muxMaxStreams > 0 && v.muxMinStreams > v.muxMaxStreams) {
    ctx.addIssue({
      code: 'custom',
      path: ['muxMinStreams'],
      message: 'min_streams > max_streams',
    });
  }
  if (v.serverType === 'anytls' && v.muxMaxStreams > 1024) {
    ctx.addIssue({
      code: 'custom',
      path: ['muxMaxStreams'],
      message: 'max_streams > 1024',
    });
  }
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
  // Round-24 C24-P2-1 form2 (`round24_readnum_strict`):
  // full-string strict parse only. parseInt prefix parsing
  // rewrote dirty stored values on a pure rename
  // ("443abc"->443, "0x10"->0, "1e3"->1); a dirty string now
  // shows the fallback and the untouched-field restore in
  // serializeProtocolSettings carries the raw value back.
  if (typeof v === 'string' && /^-?\d+$/.test(v)) {
    const parsed = Number(v);
    if (Number.isSafeInteger(parsed)) return parsed;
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
  if (aliases[lower]) return aliases[lower];
  // Round-20 C20-P2-1 (`round20_nodeform_parse`): an unknown
  // stored provider (imported / written by another panel)
  // must NOT be silently rewritten to cloudflare on open --
  // saving any unrelated field then swapped the provider
  // while dns_env still held the original credentials.
  // Preserve it verbatim; the Select renders it as an extra
  // option so the admin sees exactly what will be saved.
  return raw.trim() || 'cloudflare';
}

/** Parse `KEY=VALUE` lines into an object (xbnode wants a map, not a string).
 * Round-20 C20-P2-1 (`round20_nodeform_parse`): malformed lines
 * THROW with the line number (like parseOptionalJson) instead of
 * being silently dropped -- a pasted `CF_API_TOKEN xxx` used to
 * save "successfully" with dns_env empty and certificate
 * issuance failing on the node with no panel-side clue. */
function parseDnsEnvLines(text: string): Record<string, string> {
  const out: Record<string, string> = {};
  const lines = text.split('\n');
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line || line.startsWith('#')) continue;
    const eq = line.indexOf('=');
    if (eq <= 0) {
      throw new Error(t('nodeForm.k232', { v0: i + 1 }));
    }
    const key = line.slice(0, eq).trim();
    const value = line.slice(eq + 1).trim();
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(key)) {
      throw new Error(t('nodeForm.k233', { v0: i + 1, v1: key }));
    }
    if (Object.hasOwn(out, key)) {
      throw new Error(t('nodeForm.k234', { v0: key, v1: i + 1 }));
    }
    out[key] = value;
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
  // Round-14 C14-P2-9: strict decimal only -- parseFloat turned
  // '0x10' into 0 (= unlimited, silent widening), '1abc' into
  // 1GB and '1e3' into 1000GB. Cap at 1e6 GB sanity bound.
  if (!/^\d+(\.\d+)?$/.test(trimmed)) throw new Error(t('nodeForm.k177'));
  const n = Number(trimmed);
  if (!Number.isFinite(n) || n > 1_000_000) throw new Error(t('nodeForm.k177'));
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

/** Parse `Name: value` lines (one header per line) into pairs.
 * Round-20 C20-P2-1 (`round20_nodeform_parse`): malformed
 * lines THROW with the line number instead of being silently
 * dropped (same silent-loss family as parseDnsEnvLines). */
function parseHttpHeaderLines(text: string): [string, string][] {
  // Round-21 C21-P2-1 (`round21_stock_enum_preserve`): repeated
  // names are multi-value headers and round-trip as an array
  // (the round-20 duplicate throw silently truncated stored
  // multi-values on an unrelated save); an empty value is a
  // stored value too and is kept. A Host line here used to be
  // silently dropped at serialize time -- it now throws with
  // the line number, pointing at the dedicated Host field.
  const out: [string, string][] = [];
  const lines = text.split('\n');
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line) continue;
    const idx = line.indexOf(':');
    if (idx <= 0) {
      throw new Error(t('nodeForm.k235', { v0: i + 1 }));
    }
    const name = line.slice(0, idx).trim();
    const value = line.slice(idx + 1).trim();
    if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(name)) {
      throw new Error(t('nodeForm.k236', { v0: i + 1, v1: name }));
    }
    if (name.toLowerCase() === 'host') {
      throw new Error(t('nodeForm.k239', { v0: i + 1 }));
    }
    out.push([name, value]);
  }
  return out;
}

/** Every stored header value as its own `Name: value` line
 * (round-21 multi-value preservation; empty values kept). */
// Round-22 C22-P2-1 (`round22_nodeform_preserve_top`): HTTP
// header names are case-insensitive; a stored lowercase
// `host` key must reach the Host field (it was filtered out
// of the extra-headers text AND never read into the field,
// so an unrelated save dropped it).
function storedHostHeaderValue(headers: Record<string, unknown>): unknown {
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === 'host') return v;
  }
  return undefined;
}

function rateBpsToExactString(rateBps: number): string {
  const sign = rateBps < 0 ? '-' : '';
  const abs = Math.abs(Math.trunc(rateBps));
  const whole = Math.floor(abs / 10000);
  const frac = String(abs % 10000).padStart(4, '0').replace(/0+$/, '');
  return frac ? `${sign}${whole}.${frac}` : `${sign}${whole}`;
}

function strictGroupId(g: unknown): number | null {
  // Round-24 C24-P2-1 form1 (`round24_group_dirty_preserve`):
  // no trim (" 7 " is dirty, not group 7 -- trimming widened
  // access) and safe-integer only ("9007199254740993" must
  // not round to ...992). Dirty elements are preserved
  // verbatim on save, even when the selection is edited.
  if (typeof g === 'number' && Number.isSafeInteger(g)) return g;
  if (typeof g === 'string' && /^-?\d+$/.test(g)) {
    const parsed = Number(g);
    if (Number.isSafeInteger(parsed)) return parsed;
  }
  return null;
}

function headerValueLines(name: string, val: unknown): string[] {
  const one = (item: unknown): string =>
    typeof item === 'string'
      ? item
      : typeof item === 'number' || typeof item === 'boolean'
        ? String(item)
        : JSON.stringify(item) ?? '';
  // Round-22 (`round22_nodeform_preserve_top`): a stored
  // empty-array header renders as one empty line so the key
  // survives; serialize restores [] while it stays empty.
  if (Array.isArray(val)) {
    return val.length === 0 ? [`${name}:`] : val.map((item) => `${name}: ${one(item)}`);
  }
  return [`${name}: ${one(val)}`];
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
      muxDropUnknownKeys: false,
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
  const certObj = readObj(node.cert_config);

  // Round-21 C21-P2-1 (`round21_stock_enum_preserve`): keep the
  // stored type verbatim (naive / unknown included). Falling
  // back to vless here silently converted the node and rebuilt
  // protocol_settings on an unrelated rename+save.
  const normalizedType = node.type;

  // Round-23: strict parse only -- parseInt prefix parsing
  // turned dirty "4abc"/"6.9" into real groups (access
  // widening). Dirty elements stay out of the selector and
  // round-trip verbatim while the selection is untouched.
  const parsedGroupIds = node.group_ids
    .map(strictGroupId)
    .filter((n): n is number => n !== null);

  const alpnArr = Array.isArray(tlsSettings.alpn)
    ? tlsSettings.alpn
    : Array.isArray(tlsObj.alpn)
      ? tlsObj.alpn
      : Array.isArray(ps.alpn)
        ? ps.alpn
        : [];

  // Round-24 form2: existing node shows exactly what is
  // stored (empty/missing/non-array -> empty text); the
  // default table is for NEW nodes only. Untouched save
  // restores the raw stored value either way.
  const paddingArr = Array.isArray(ps.padding_scheme)
    ? ps.padding_scheme.map(String).join('\n')
    : '';

  const networkVal = readStr(ps, 'network', 'tcp');

  // TCP + HTTP camouflage header (original `tcp-http` preset shape).
  const tcpHeaderObj = readObj(netSettings.header);
  const tcpHttpReq = readObj(tcpHeaderObj.request);
  const tcpHttpReqHeaders = readObj(tcpHttpReq.headers);
  const tcpHttpExtraHeadersText = Object.entries(tcpHttpReqHeaders)
    .filter(([k]) => k.toLowerCase() !== 'host')
    .flatMap(([k, v]) => headerValueLines(k, v))
    .join('\n');

  return {
    serverType: normalizedType,
    name: node.name,
    code: node.code ?? '',
    host: node.host,
    port: node.port,
    serverPort: node.server_port,
    rate: rateBpsToExactString(node.rate_bps),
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
    // Round-21 (`round21_stock_enum_preserve`): stored enum
    // values echo verbatim instead of falling back.
    tcpHeaderType: readStr(tcpHeaderObj, 'type', 'none') || 'none',
    tcpHttpHost: firstHeaderValue(storedHostHeaderValue(tcpHttpReqHeaders)),
    tcpHttpPath: firstHeaderValue(tcpHttpReq.path, '/'),
    tcpHttpMethod: readStr(tcpHttpReq, 'method', 'GET') || 'GET',
    tcpHttpVersion: readStr(tcpHttpReq, 'version', '1.1') || '1.1',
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
    tlsAlpnText: alpnArr.map(String).join(','),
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
    muxMaxConnections: readNum(muxObj, 'max_connections', 0),
    muxMinStreams: readNum(muxObj, 'min_streams', 0),
    muxMaxStreams: readNum(muxObj, 'max_streams', 0),
    muxPadding: readBool(muxObj, 'padding', false),
    muxDropUnknownKeys: false,
    // Round-22 C22-P2-1 (`round22_nodeform_preserve_top`):
    // legacy cert_config stores the mode under `mode` (the
    // node-config forwarder normalizes mode -> cert_mode);
    // reading only cert_mode showed "none" and an unrelated
    // save cleared the whole certificate config.
    certMode: readStr(certObj, 'cert_mode', '') || readStr(certObj, 'mode', '') || 'none',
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
  initial?: NodeFormValues | null,
): Record<string, unknown> {
  // Round-24 C24-P2-1 form1/2 (`round24_inner_untouched_restore`):
  // field-level untouched preservation for protocol_settings
  // inner fields. A field the admin did not edit carries its
  // raw stored value back verbatim (dirty strings, non-bool
  // bools, comma/newline elements, multi-value hosts, absent
  // keys stay absent -- no default insertion on rename),
  // even when an adjacent field was edited.
  const untouched = (field: keyof NodeFormValues): boolean =>
    preserveExisting && initial != null && v[field] === initial[field];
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

  const parsedFinalmask = untouched('finalmaskText')
    ? null
    : parseOptionalJson(v.finalmaskText, t('nodeForm.k009'), 'object');
  const preservedTlsSettings =
    preserveExisting && base.tls_settings !== undefined ? base.tls_settings : null;
  const preservedRealitySettings =
    preserveExisting && base.reality_settings !== undefined ? base.reality_settings : null;

  const buildTransportSettings = () => {
    const netBase =
      preserveExisting && readStr(base, 'network', '') === v.network
        ? { ...existingNetSettings }
        : {};
    // Round-29 C29-P2-1 (`round29_network_switch_host`):
    // ws/h2/httpupgrade/xhttp share the displayed Host
    // field. Switching among them cleared netBase while
    // the untouched guard skipped writing the displayed
    // Host -- silent loss in all 12 directions. Chosen
    // side: displayed Host is written in the target
    // shape and custom (non-Host) headers are preserved.
    const hostTransports = ['ws', 'h2', 'httpupgrade', 'xhttp'];
    // Round-30 C30-P2-1 (`round30_host_switch_any_source`):
    // ANY source transport (grpc/tcp/kcp/quic/unknown)
    // switching INTO a Host transport keeps the displayed
    // Host + custom headers; round-29 only covered
    // Host->Host switches and the rest silently dropped.
    const switchedHostTransport =
      preserveExisting &&
      initial != null &&
      initial.network !== v.network &&
      hostTransports.includes(v.network);
    // Round-30 C30-P2-1 (`round30_multi_host_preserve`):
    // every distinct stored Host (host string/array,
    // headers Host/host string/array, extra.headers Host)
    // rides the switch where the target shape can hold
    // it (h2 array, ws/httpupgrade headers array); the
    // displayed field stays the first. xhttp holds one
    // string -- multi-host is listed in the dirty list
    // so the collapse is explicit, never silent.
    const storedHosts: string[] = [];
    if (switchedHostTransport && untouched('wsHost')) {
      const pushHost = (val: unknown) => {
        const vals = Array.isArray(val) ? val : [val];
        for (const item of vals) {
          if (typeof item === 'string' && item.trim() && !storedHosts.includes(item.trim())) {
            storedHosts.push(item.trim());
          }
        }
      };
      const srcHeaders = readObj(existingNetSettings.headers);
      const srcExtraHeaders = readObj(readObj(existingNetSettings.extra).headers);
      // Displayed-first order mirrors readTransportHost.
      if (initial.network === 'xhttp' || initial.network === 'h2') {
        pushHost(existingNetSettings.host);
        pushHost(srcHeaders.Host); pushHost(srcHeaders.host);
      } else {
        pushHost(srcHeaders.Host); pushHost(srcHeaders.host);
        pushHost(existingNetSettings.host);
      }
      pushHost(srcExtraHeaders.Host); pushHost(srcExtraHeaders.host);
    }
    const switchHosts =
      storedHosts.length > 0 ? storedHosts : v.wsHost.trim() ? [v.wsHost.trim()] : [];
    const hostHeadersSource = switchedHostTransport
      ? {
          ...readObj(existingNetSettings.headers),
          ...readObj(readObj(existingNetSettings.extra).headers),
        }
      : netBase.headers;
    const writeDisplayedHost = !untouched('wsHost') || switchedHostTransport;
    if (v.network === 'xhttp') {
      const parsedExtra = untouched('xhttpExtraText')
        ? null
        : parseOptionalJson(v.xhttpExtraText, t('nodeForm.k010'), 'object');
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
      // Xray XHTTP uses top-level `host` and forbids `Host`
      // inside `headers` (established semantics) -- but only
      // when the host/extra field was actually edited;
      // untouched stored shapes round-trip verbatim.
      if (writeDisplayedHost) {
        const cleanedHeaders = stripHostHeader(hostHeadersSource);
        if (cleanedHeaders) {
          next.headers = cleanedHeaders;
        } else {
          delete next.headers;
        }
        if (switchHosts.length > 0) {
          next.host = switchHosts[0];
        } else {
          delete next.host;
        }
      }
      if (untouched('xhttpExtraText')) {
        if ('extra' in netBase) next.extra = netBase.extra;
        else if (switchedHostTransport && 'extra' in existingNetSettings) {
          // Round-30 C30-P2-1 (`round30_extra_carry_switch`):
          // ws->xhttp displayed extra JSON used to lose
          // every non-headers key. Carry it; headers were
          // merged into next.headers above, so drop the
          // duplicate headers key (explicit dedup).
          const carried = { ...readObj(existingNetSettings.extra) };
          if (writeDisplayedHost) delete carried.headers;
          if (Object.keys(carried).length > 0) next.extra = carried;
          else delete next.extra;
        } else delete next.extra;
      } else if (parsedExtra !== null) {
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
      if (writeDisplayedHost) {
        const cleanedHeaders = stripHostHeader(hostHeadersSource);
        if (switchHosts.length > 0) {
          next.headers = {
            ...(cleanedHeaders ?? {}),
            Host: switchHosts.length > 1 ? switchHosts : switchHosts[0],
          };
          next.host = switchHosts[0];
        } else {
          delete next.host;
          if (cleanedHeaders) {
            next.headers = cleanedHeaders;
          } else {
            delete next.headers;
          }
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
      if (writeDisplayedHost) {
        const cleanedHeaders = stripHostHeader(hostHeadersSource);
        if (cleanedHeaders) {
          next.headers = cleanedHeaders;
        } else {
          delete next.headers;
        }
        if (switchHosts.length > 0) {
          next.host = switchHosts;
        } else {
          delete next.host;
        }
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
        // Round-23: untouched host + extra-header text ->
        // stored header entries verbatim (dual-case host
        // keys, Host:[""], empty-array case variants all
        // survive; the single-value field cannot represent
        // them). Edited text rebuilds canonically below.
        if (preserveExisting) {
          const storedReq = readObj(readObj(existingNetSettings.header).request);
          const storedHeaders = readObj(storedReq.headers);
          const storedExtraText = Object.entries(storedHeaders)
            .filter(([k]) => k.toLowerCase() !== 'host')
            .flatMap(([k, val]) => headerValueLines(k, val))
            .join('\n');
          const storedHostVal = storedHostHeaderValue(storedHeaders);
          if (
            v.tcpHttpExtraHeadersText === storedExtraText &&
            host === firstHeaderValue(storedHostVal)
          ) {
            return {
              header: {
                ...readObj(existingNetSettings.header),
                type: 'http',
                request: {
                  ...storedReq,
                  version: v.tcpHttpVersion,
                  method: v.tcpHttpMethod,
                  path: (() => {
                    const p = v.tcpHttpPath.trim() || '/';
                    return Array.isArray(storedReq.path) &&
                      firstHeaderValue(storedReq.path, '/') === p
                      ? storedReq.path
                      : [p];
                  })(),
                  headers: { ...storedHeaders },
                },
                // Round-24 form2: stored response block and
                // request/header extra keys survive; the
                // fixed template is only for new blocks.
                response:
                  readObj(existingNetSettings.header).response ??
                  { version: '1.1', status: '200', reason: 'OK' },
              },
            };
          }
        }
        // Round-21 (`round21_stock_enum_preserve`): a stored
        // multi-value Host / path array survives an unrelated
        // save verbatim while the single-value field still
        // shows its first entry; editing the field replaces it.
        const existingHeader = readObj(existingNetSettings.header);
        const existingReq = readObj(existingHeader.request);
        const existingReqHeaders = readObj(existingReq.headers);
        const storedHost = storedHostHeaderValue(existingReqHeaders);
        // Round-24 form1: editing extra headers must not
        // collapse dual-case host keys -- untouched host
        // copies every stored host-case entry verbatim.
        if (preserveExisting && untouched('tcpHttpHost')) {
          for (const [k, val] of Object.entries(existingReqHeaders)) {
            if (k.toLowerCase() === 'host') headers[k] = val;
          }
        } else if (host) {
          headers.Host =
            preserveExisting && firstHeaderValue(storedHost) === host
              ? storedHost
              : [host];
        } else if (preserveExisting && Array.isArray(storedHost) && storedHost.length === 0) {
          headers.Host = [];
        }
        // Round-25 form1d: editing Host must not parse the
        // untouched extra-header text (a stored bad-name
        // header blocked the edit; non-string values were
        // String()-ified). Untouched: stored non-host
        // entries verbatim. Edited: parse loud as before.
        if (preserveExisting && untouched('tcpHttpExtraHeadersText')) {
          for (const [k, val] of Object.entries(existingReqHeaders)) {
            if (k.toLowerCase() !== 'host') headers[k] = val;
          }
        }
        for (const [k, val] of preserveExisting &&
        untouched('tcpHttpExtraHeadersText')
          ? []
          : parseHttpHeaderLines(v.tcpHttpExtraHeadersText)) {
          // Exact-case grouping: X-A and x-a are distinct
          // stored keys and must not collapse into one.
          if (Array.isArray(headers[k])) {
            (headers[k] as string[]).push(val);
          } else {
            headers[k] = [val];
          }
        }
        // Round-22 (`round22_nodeform_preserve_top`): restore
        // stored empty-array headers that still render empty.
        if (preserveExisting) {
          for (const [k, val] of Object.entries(existingReqHeaders)) {
            if (
              Array.isArray(val) &&
              val.length === 0 &&
              Array.isArray(headers[k]) &&
              (headers[k] as string[]).length === 1 &&
              (headers[k] as string[])[0] === ''
            ) {
              headers[k] = [];
            }
          }
        }
        const path = v.tcpHttpPath.trim() || '/';
        return {
          header: {
            ...existingHeader,
            type: 'http',
            request: {
              ...existingReq,
              version: v.tcpHttpVersion,
              method: v.tcpHttpMethod,
              path:
                preserveExisting &&
                Array.isArray(existingReq.path) &&
                firstHeaderValue(existingReq.path, '/') === path
                  ? existingReq.path
                  : [path],
              headers,
            },
            response:
              existingHeader.response ??
              { version: '1.1', status: '200', reason: 'OK' },
          },
        };
      }
      if (v.tcpHeaderType === 'none') {
        return { header: { type: 'none' } };
      }
      // Stored header type outside none/http: keep the stored
      // header block verbatim instead of rewriting it to none.
      const existingHeader = readObj(existingNetSettings.header);
      return {
        header:
          preserveExisting && Object.keys(existingHeader).length > 0
            ? existingHeader
            : { type: v.tcpHeaderType },
      };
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

  const buildEchBlock = (prevEch: unknown) => {
    const next: Record<string, unknown> = {
      ...readObj(prevEch),
      enabled: v.echEnabled,
    };
    // Round-25 form1c: editing config/key while ECH is
    // disabled (or dirty-enabled) must land, not be
    // swallowed by the disabled branch.
    if (v.echEnabled || !untouched('echConfig')) {
      next.config = v.echConfig.trim();
    }
    if (v.echEnabled || !untouched('echKey')) {
      next.key = v.echKey.trim();
    }
    return next;
  };

  // Original `multiplex` block (VMess / VLESS / Trojan / AnyTLS). When
  // disabled the key is removed so a stale enabled block never survives an
  // edit; renderers + node config already consume it.
  const applyMultiplex = (target: Record<string, unknown>) => {
    if (!v.muxEnabled) {
      delete target.multiplex;
      return target;
    }
    if (v.serverType === 'anytls') {
      // Round-4 T2: AnyTLS writes only the server-side cap. Writing
      // protocol/max_connections/padding/brutal here previously made
      // subscriptions emit wrong-layer smux/multiplex and could make
      // RsNode reject the node config (brutal).
      // Round-25 form1c: stored extra keys (protocol/extra)
      // are preserved verbatim on an adjacent edit instead
      // of being silently dropped; the UI still only edits
      // enabled/max_streams and subscriptions still do not
      // emit AnyTLS multiplex (backend face unchanged).
      const next: Record<string, unknown> = {
        ...(preserveExisting ? readObj(base.multiplex) : {}),
        enabled: true,
      };
      if (v.muxMaxStreams > 0) next.max_streams = v.muxMaxStreams;
      else delete next.max_streams;
      target.multiplex = next;
      return target;
    }
    // Round-5 U4: Brutal is rejected on every protocol (node core
    // refuses the whole config); never write it.
    // Round-6 V5 (C-M1): max_connections XOR streams -- writing
    // both is rejected by save validation. Streams win when set.
    const next: Record<string, unknown> = {
      // Round-25 form1c: unknown stored mux keys survive an
      // adjacent edit verbatim (backend validation loud-
      // rejects them at save; silently deleting them here
      // hid the stored shape from the admin).
      ...(preserveExisting ? readObj(base.multiplex) : {}),
      enabled: true,
      protocol: v.muxProtocol.trim().toLowerCase() || 'yamux',
      padding: v.muxPadding,
    };
    // XOR rebuild below must not keep stale stream/conn
    // keys from the spread when the form edited them.
    delete next.max_connections;
    delete next.min_streams;
    delete next.max_streams;
    if (v.muxMinStreams > 0 || v.muxMaxStreams > 0) {
      if (v.muxMinStreams > 0) next.min_streams = v.muxMinStreams;
      if (v.muxMaxStreams > 0) next.max_streams = v.muxMaxStreams;
    } else if (v.muxMaxConnections > 0) {
      next.max_connections = v.muxMaxConnections;
    }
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
    } else if (
      preserveExisting &&
      (untouched('finalmaskText') ||
        v.finalmaskText === formatOptionalJson(base.finalmask)) &&
      base.finalmask !== undefined
    ) {
      // Round-23: untouched empty-container finalmask ({})
      // round-trips instead of being deleted.
      target.finalmask = base.finalmask;
    } else {
      delete target.finalmask;
    }
    return target;
  };

  const result = ((): Record<string, unknown> => {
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
        applyMultiplex({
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
                  // Round-30 C30-P2-3 (`round30_ech_relevance`):
                  // socks/http ECH switch was dead (spread
                  // preserved stored ech, toggle never landed).
                  ech: buildEchBlock(existingTlsSettings.ech),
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
                  // Round-30 C30-P2-3 (`round30_ech_relevance`):
                  // socks/http ECH switch was dead (spread
                  // preserved stored ech, toggle never landed).
                  ech: buildEchBlock(existingTlsSettings.ech),
                }
              : preservedTlsSettings,
        }),
      );
    }

    case 'mieru':
      return applyFinalmask(
        dropMultiplex({
          ...base,
          // Round-21 (`round21_stock_enum_preserve`): TCP/UDP
          // canonicalise case; anything else is a stored value
          // and is kept verbatim instead of becoming TCP.
          transport: ['TCP', 'UDP'].includes(v.mieruTransport.trim().toUpperCase())
            ? v.mieruTransport.trim().toUpperCase()
            : v.mieruTransport.trim(),
          traffic_pattern: v.mieruTrafficPattern.trim(),
        }),
      );

    default:
      // Round-21 C21-P2-1 (`round21_stock_enum_preserve`):
      // unsupported stored type (naive / unknown): the panel
      // does not gain a Naive editor here -- protocol_settings
      // is returned verbatim so a rename+save cannot destroy
      // it. Switching to a supported protocol in the selector
      // is the explicit conversion path (preserveExisting
      // false, settings rebuilt for the chosen protocol).
      return { ...base };
  }
  })();
  // Round-24 inner untouched restore (see `untouched`):
  // put raw stored values back for every unedited field;
  // absent stored keys delete any inserted default.
  if (preserveExisting && initial) {
    const restore = (
      field: keyof NodeFormValues,
      path: string[],
      key: string,
      existingObj: Record<string, unknown>,
    ) => {
      if (!untouched(field)) return;
      let tgt: Record<string, unknown> = result;
      for (const seg of path) {
        const next = tgt[seg];
        if (typeof next !== 'object' || next === null || Array.isArray(next)) return;
        tgt = next as Record<string, unknown>;
      }
      if (key in existingObj) tgt[key] = existingObj[key];
      else delete tgt[key];
    };
    const existingMux = readObj(base.multiplex);
    // Round-25 C25-P2-1 form1 (`round25_nodeform_field_restore`):
    // tls is a mode number only for vmess/vless/trojan/
    // socks/http. For hy/tuic/anytls it is the TLS object:
    // the old guard restored the (absent/dirty) stored tls
    // over the built block and swallowed SNI/ALPN edits.
    // Now: mode protocols restore the mode; object
    // protocols keep the built block when a TLS field was
    // edited (missing/non-object stored tls is replaced by
    // the edit) and carry the raw stored value back only
    // when every TLS field is untouched.
    const tlsObjectProtocol = ['hysteria', 'tuic', 'anytls'].includes(
      v.serverType,
    );
    if (!tlsObjectProtocol) {
      restore('tlsMode', [], 'tls', base);
    } else if (
      untouched('tlsServerName') &&
      untouched('tlsAllowInsecure') &&
      untouched('tlsAlpnText') &&
      untouched('echEnabled') &&
      untouched('echConfig') &&
      untouched('echKey')
    ) {
      if ('tls' in base) result.tls = base.tls;
      else delete result.tls;
    }
    // Only the visible protocol owns version; hidden defaults must not undo edits.
    const versionField = { hysteria: 'hyVersion', tuic: 'tuicVersion', socks: 'socksVersion' } as const;
    if (Object.hasOwn(versionField, v.serverType)) {
      restore(versionField[v.serverType as keyof typeof versionField], [], 'version', base);
    }
    restore('hyUpMbps', ['bandwidth'], 'up', existingBw);
    restore('hyDownMbps', ['bandwidth'], 'down', existingBw);
    restore('hyHopInterval', [], 'hop_interval', base);
    restore('ssCipher', [], 'cipher', base);
    restore('ssPlugin', [], 'plugin', base);
    restore('ssPluginOpts', [], 'plugin_opts', base);
    restore('vlessFlow', [], 'flow', base);
    restore('vlessEncryptionEnabled', ['encryption'], 'enabled', existingEncryption);
    restore('vlessEncryption', ['encryption'], 'encryption', existingEncryption);
    restore('vlessDecryption', ['encryption'], 'decryption', existingEncryption);
    restore('network', [], 'network', base);
    // Round-28 C28-P2-2 (`round28_network_switch_no_residue`):
    // transport field restore only within the SAME stored
    // transport. Across a switch it resurrected the old
    // transport's path/serviceName/mode and deleted the
    // displayed default of the new one (tcp->ws left
    // network_settings:{}, ws->grpc kept path).
    const storedNetwork = readStr(base, 'network', '');
    if (storedNetwork === v.network) {
      restore('wsPath', ['network_settings'], 'path', existingNetSettings);
      restore('grpcServiceName', ['network_settings'], 'serviceName', existingNetSettings);
      restore('xhttpMode', ['network_settings'], 'mode', existingNetSettings);
    }
    restore('tlsServerName', ['tls_settings'], 'server_name', existingTlsSettings);
    restore('tlsServerName', ['tls'], 'server_name', existingTlsObj);
    restore('tlsAllowInsecure', ['tls_settings'], 'allow_insecure', existingTlsSettings);
    restore('tlsAllowInsecure', ['tls'], 'allow_insecure', existingTlsObj);
    restore('tlsAlpnText', ['tls_settings'], 'alpn', existingTlsSettings);
    restore('tlsAlpnText', ['tls'], 'alpn', existingTlsObj);
    restore('tlsAlpnText', [], 'alpn', base);
    restore('utlsEnabled', ['utls'], 'enabled', existingUtls);
    restore('utlsFingerprint', ['utls'], 'fingerprint', existingUtls);
    if (untouched('utlsEnabled') && untouched('utlsFingerprint') && !('utls' in base)) {
      delete result.utls;
    }
    // Round-25 form1c: ECH field-level restore (was
    // whole-group: editing config collapsed a dirty
    // enabled). echPublicName is derived from config, so
    // it has no stored key of its own.
    for (const parent of ['tls_settings', 'tls'] as const) {
      const existingParent =
        parent === 'tls' ? existingTlsObj : existingTlsSettings;
      const existingEch = readObj(existingParent.ech);
      restore('echEnabled', [parent, 'ech'], 'enabled', existingEch);
      restore('echConfig', [parent, 'ech'], 'config', existingEch);
      restore('echKey', [parent, 'ech'], 'key', existingEch);
      if (
        untouched('echEnabled') &&
        untouched('echConfig') &&
        untouched('echKey') &&
        !('ech' in existingParent)
      ) {
        const tgt = result[parent];
        if (typeof tgt === 'object' && tgt !== null && !Array.isArray(tgt)) {
          delete (tgt as Record<string, unknown>).ech;
        }
      }
    }
    const realityFields = [
      'realityServerName',
      'realityServerPort',
      'realityPrivateKey',
      'realityPublicKey',
      'realityShortId',
      'realitySpiderX',
      'realityMldsa65Seed',
      'realityMldsa65Verify',
      'realitySupportX25519Mlkem768',
    ] as const;
    if (realityFields.every((f) => untouched(f))) {
      if ('reality_settings' in base) result.reality_settings = base.reality_settings;
      // Round-25 form1b: missing reality_settings is NOT
      // inserted as a default block on rename, even when
      // tlsMode=2 (empty private_key block落库). Editing a
      // reality field or switching tlsMode builds it.
      // Round-26 C26-P2-1: a tlsMode switch away from
      // Reality must not insert reality_settings:null
      // when none was stored.
      else if (result.reality_settings === null || untouched('tlsMode')) delete result.reality_settings;
    } else if (result.reality_settings) {
      // Round-25 form1c: field-level restore inside the
      // reality block; editing one field no longer
      // collapses dirty neighbours (server_port string,
      // allow_insecure 'yes', spider_x spaces, mldsa65
      // dual keys, support flag string).
      const rs = ['reality_settings'];
      restore('realityServerName', rs, 'server_name', existingReality);
      restore('realityServerPort', rs, 'server_port', existingReality);
      restore('realityPrivateKey', rs, 'private_key', existingReality);
      restore('realityPublicKey', rs, 'public_key', existingReality);
      restore('realityShortId', rs, 'short_id', existingReality);
      restore('realitySpiderX', rs, 'spider_x', existingReality);
      if (untouched('realityMldsa65Seed')) {
        restore('realityMldsa65Seed', rs, 'mldsa65Seed', existingReality);
        restore('realityMldsa65Seed', rs, 'mldsa65_seed', existingReality);
      }
      if (untouched('realityMldsa65Verify')) {
        restore('realityMldsa65Verify', rs, 'mldsa65Verify', existingReality);
        restore('realityMldsa65Verify', rs, 'mldsa65_verify', existingReality);
        restore('realityMldsa65Verify', rs, 'pqv', existingReality);
      }
      if (untouched('realitySupportX25519Mlkem768')) {
        restore(
          'realitySupportX25519Mlkem768',
          rs,
          'support_x25519mlkem768',
          existingReality,
        );
        restore(
          'realitySupportX25519Mlkem768',
          rs,
          'support-x25519mlkem768',
          existingReality,
        );
      }
      // allow_insecure / dest have no form field: raw
      // stored values always carry back; dest port sync
      // only when server_port was actually edited.
      const realityOut = readObj(result.reality_settings);
      if ('allow_insecure' in existingReality) {
        realityOut.allow_insecure = existingReality.allow_insecure;
      } else {
        delete realityOut.allow_insecure;
      }
      if (untouched('realityServerPort') && 'dest' in existingReality) {
        realityOut.dest = existingReality.dest;
      }
      result.reality_settings = realityOut;
    }
    const muxFields = [
      'muxEnabled',
      'muxProtocol',
      'muxMaxConnections',
      'muxMinStreams',
      'muxMaxStreams',
      'muxPadding',
    ] as const;
    // Round-26 C26-P1-1 (`round26_mux_toggle_off`): an
    // explicit toggle-off deletes the whole block. The
    // round-25 revival branch below only serves a stored
    // DISABLED block whose sub-fields were edited; it must
    // not resurrect a block the admin just switched off
    // (clean vmess/vless/trojan/anytls mux could not be
    // turned off, and Vision+mux had no self-rescue).
    if (!untouched('muxEnabled') && !v.muxEnabled) {
      delete result.multiplex;
    } else if (muxFields.every((f) => untouched(f)) && !v.muxDropUnknownKeys) {
      // Disabled/absent mux block stays exactly as stored;
      // enabled XOR fields are not dropped on rename.
      if ('multiplex' in base) result.multiplex = base.multiplex;
      else delete result.multiplex;
    } else if ('multiplex' in base) {
      // Round-25 form1c: field-level restore; editing
      // max_streams no longer collapses dirty protocol /
      // padding / XOR neighbours or unknown keys. A
      // disabled stored block edited in a sub-field keeps
      // its stored shape plus the edited field.
      if (!result.multiplex) {
        result.multiplex = { ...existingMux };
        if (!untouched('muxMaxStreams')) {
          if (v.muxMaxStreams > 0) {
            (result.multiplex as Record<string, unknown>).max_streams =
              v.muxMaxStreams;
          } else {
            delete (result.multiplex as Record<string, unknown>)
              .max_streams;
          }
        }
        if (!untouched('muxMinStreams')) {
          if (v.muxMinStreams > 0) {
            (result.multiplex as Record<string, unknown>).min_streams =
              v.muxMinStreams;
          } else {
            delete (result.multiplex as Record<string, unknown>)
              .min_streams;
          }
        }
        if (!untouched('muxMaxConnections')) {
          if (v.muxMaxConnections > 0) {
            (result.multiplex as Record<string, unknown>).max_connections =
              v.muxMaxConnections;
          } else {
            delete (result.multiplex as Record<string, unknown>)
              .max_connections;
          }
        }
        if (!untouched('muxProtocol')) {
          (result.multiplex as Record<string, unknown>).protocol =
            v.muxProtocol;
        }
        if (!untouched('muxPadding')) {
          (result.multiplex as Record<string, unknown>).padding =
            v.muxPadding;
        }
      }
      const mx = ['multiplex'];
      restore('muxEnabled', mx, 'enabled', existingMux);
      restore('muxProtocol', mx, 'protocol', existingMux);
      restore('muxMaxConnections', mx, 'max_connections', existingMux);
      restore('muxMinStreams', mx, 'min_streams', existingMux);
      restore('muxMaxStreams', mx, 'max_streams', existingMux);
      restore('muxPadding', mx, 'padding', existingMux);
      // Editing limits selects one mode. Restore untouched raw values first,
      // then remove only the old mode so it cannot invalidate the explicit edit.
      if (v.serverType !== 'anytls' &&
          (!untouched('muxMaxConnections') || !untouched('muxMinStreams') || !untouched('muxMaxStreams'))) {
        const multiplex = readObj(result.multiplex);
        if (v.muxMinStreams > 0 || v.muxMaxStreams > 0) delete multiplex.max_connections;
        else {
          delete multiplex.min_streams;
          delete multiplex.max_streams;
        }
      }
    }
    if (v.muxDropUnknownKeys && result.multiplex && typeof result.multiplex === 'object' && !Array.isArray(result.multiplex)) {
      const allowed = v.serverType === 'anytls'
        ? ['enabled', 'max_streams']
        : ['enabled', 'protocol', 'max_connections', 'min_streams', 'max_streams', 'padding'];
      const kept: Record<string, unknown> = {};
      for (const k of allowed) {
        if (k in (result.multiplex as Record<string, unknown>)) {
          kept[k] = (result.multiplex as Record<string, unknown>)[k];
        }
      }
      result.multiplex = kept;
    }
    restore('anytlsPaddingText', [], 'padding_scheme', base);
    restore('mieruTransport', [], 'transport', base);
    restore('mieruTrafficPattern', [], 'traffic_pattern', base);
    restore('tuicCongestion', [], 'congestion_control', base);
    restore('tuicUdpRelayMode', [], 'udp_relay_mode', base);
    if (untouched('hyObfsOpen') && untouched('hyObfsPassword')) {
      if ('obfs' in base) result.obfs = base.obfs;
      else delete result.obfs;
    } else if (result.obfs) {
      // Round-25 form1c: editing obfs password no longer
      // collapses dirty open/type.
      restore('hyObfsOpen', ['obfs'], 'open', existingObfs);
      restore('hyObfsPassword', ['obfs'], 'password', existingObfs);
      const obfsOut = readObj(result.obfs);
      // Round-26 C26-P2-1: editing the password of a
      // missing/non-object obfs must not insert a
      // type:'salamander' default the admin never chose.
      if ('type' in existingObfs) obfsOut.type = existingObfs.type;
      else delete obfsOut.type;
      result.obfs = obfsOut;
    }
    const tcpFields = [
      'tcpHeaderType',
      'tcpHttpHost',
      'tcpHttpPath',
      'tcpHttpMethod',
      'tcpHttpVersion',
      'tcpHttpExtraHeadersText',
    ] as const;
    if (
      v.network === 'tcp' &&
      readStr(base, 'network', '') === 'tcp' &&
      (tcpFields.every((f) => untouched(f)) ||
        (untouched('tcpHeaderType') && v.tcpHeaderType !== 'http'))
    ) {
      restore('tcpHeaderType', ['network_settings'], 'header', existingNetSettings);
    }
    restore('finalmaskText', [], 'finalmask', base);
    // Round-25 form1f: non-object nested containers carry
    // back verbatim while their fields are untouched
    // (string network_settings/tls_settings/utls/
    // encryption/bandwidth used to collapse to {}).
    // Round-25 form1b: missing containers are not
    // inserted as {} / null on rename.
    const container = (
      key: string,
      fields: (keyof NodeFormValues)[],
    ) => {
      if (!fields.every((f) => untouched(f))) return;
      if (key in base) result[key] = base[key];
      else delete result[key];
    };
    container('network_settings', [
      'network',
      'wsPath',
      'wsHost',
      'grpcServiceName',
      'xhttpMode',
      'xhttpExtraText',
      'tcpHeaderType',
      'tcpHttpHost',
      'tcpHttpPath',
      'tcpHttpMethod',
      'tcpHttpVersion',
      'tcpHttpExtraHeadersText',
    ]);
    container('tls_settings', [
      'tlsMode',
      'tlsServerName',
      'tlsAllowInsecure',
      'tlsAlpnText',
      'echEnabled',
      'echConfig',
      'echKey',
    ]);
    container('utls', ['utlsEnabled', 'utlsFingerprint']);
    container('encryption', [
      'vlessEncryptionEnabled',
      'vlessEncryption',
      'vlessDecryption',
    ]);
    container('bandwidth', ['hyUpMbps', 'hyDownMbps']);
    // Round-26 C26-P2-1 (`round26_no_empty_container_insert`):
    // a tlsMode switch / adjacent edit must not insert an
    // empty tls_settings/tls container that was never
    // stored (vless 2->1 inserted tls_settings:{}, tuic
    // ALPN-only edit inserted tls:{}).
    // Round-28 C28-P2-2: network switch (tcp->kcp/quic)
    // and adjacent edits must not insert empty
    // network_settings/utls/encryption/bandwidth/obfs
    // containers that were never stored either.
    for (const key of [
      'tls_settings', 'tls', 'reality_settings',
      'network_settings', 'utls', 'encryption', 'bandwidth', 'obfs',
    ] as const) {
      const val = result[key];
      if (
        !(key in base) &&
        (val === null ||
          (typeof val === 'object' && val !== null && !Array.isArray(val) &&
            Object.keys(val as Record<string, unknown>).length === 0))
      ) {
        // Round-27 C27-P2-1 (`round27_tls_null_no_insert`):
        // reverse tlsMode switches inserted
        // tls_settings:null when it was never stored.
        delete result[key];
      }
    }
  }
  return result;
}

interface NodeFormDrawerProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  // Round-14 C14-P2-2: drawer save registers in the page mutex.
  actionMutex?: ActionMutex;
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

const FALLBACK_MUTEX: ActionMutex = {
  pending: false,
  pendingRef: { current: false },
  register: () => {},
};

export function NodeFormDrawer({
  open,
  onOpenChange,
  actionMutex,
  editingNode,
  allNodes,
  groups,
  routes,
  machines,
}: NodeFormDrawerProps) {
  const toast = useToast();
  const queryClient = useQueryClient();
  const formId = useId();
  const fieldId = (name: string) => `${formId}-${name}`;
  const { writing, runWrite } = useWriteLock();
  const runDrawerWrite = (write: () => Promise<unknown>) => {
    if (actionMutex?.pendingRef.current) return;
    void runWrite(write);
  };

  const form = useForm<NodeFormValues>({
    resolver: async (values, context, options) => {
      // Untouched legacy values outside the current protocol's editor must
      // round-trip. Validate the active fields normally and restore only the
      // hidden stored numbers after validation, before serialization.
      const stored = editingNode ? buildDefaultValues(editingNode) : null;
      const validated = { ...values };
      const defaults = buildDefaultValues(null);
      const type = values.serverType;
      const modeTls = ['vmess', 'vless', 'trojan', 'socks', 'http'].includes(type);
      const mux = ['vmess', 'vless', 'trojan', 'anytls'].includes(type) && values.muxEnabled;
      const fields = [
        ['tlsMode', modeTls],
        ['realityServerPort', ['vless', 'trojan'].includes(type) && Number(values.tlsMode) === 2],
        ['hyVersion', type === 'hysteria'],
        ['hyUpMbps', type === 'hysteria'],
        ['hyDownMbps', type === 'hysteria'],
        ['hyHopInterval', type === 'hysteria'],
        ['tuicVersion', type === 'tuic'],
        ['socksVersion', type === 'socks'],
        ['muxMaxConnections', mux && type !== 'anytls'],
        ['muxMinStreams', mux && type !== 'anytls'],
        ['muxMaxStreams', mux],
        ['certHttpPort', values.certMode === 'http'],
      ] as const;
      const preserved: Partial<Record<(typeof fields)[number][0], number>> = {};
      for (const [field, visible] of fields) {
        if (stored && !visible && values[field] === stored[field]) {
          preserved[field] = values[field];
          validated[field] = defaults[field];
        }
      }
      const result = await zodResolver(nodeFormSchemaRefined)(validated, context, options);
      if (Object.keys(result.errors).length > 0) return { values: {}, errors: result.errors };
      return { values: { ...result.values, ...preserved } as NodeFormValues, errors: {} };
    },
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

  // R3 C-M8: populate ONCE per (open, node id); list refetch
  // creates a new editingNode identity and must not wipe edits.
  const populatedForRef = useRef<string | null>(null);
  // Round-9 C9-P1-2: identity is per-open session, not node id
  // (new<->new and same-id reopen must not share identity).
  const drawerSessionRef = useRef(0);
  useEffect(() => {
    if (!open) {
      populatedForRef.current = null;
      drawerSessionRef.current += 1;
      setCertDnsEnvVisible(false);
      return;
    }
    const key = `${drawerSessionRef.current}:${String(editingNode?.id ?? 'new')}`;
    if (populatedForRef.current === key) return;
    populatedForRef.current = key;
    setCertDnsEnvVisible(false);
    {
      const defaults = buildDefaultValues(editingNode);
      form.reset(defaults);
      updateCertDnsEnvHasValue(Boolean(defaults.certDnsEnv));
    }
    // updateCertDnsEnvHasValue is stable in effect (ref-guarded setState)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [editingNode, form, open]);

  const serverType = useWatch({ control: form.control, name: 'serverType' });
  const parentOptions = allNodes.filter((n) => n.id !== editingNode?.id && n.type === serverType);
  const network = useWatch({ control: form.control, name: 'network' });
  const tcpHeaderType = useWatch({ control: form.control, name: 'tcpHeaderType' });
  const tcpHttpMethod = useWatch({ control: form.control, name: 'tcpHttpMethod' });
  const tcpHttpVersion = useWatch({ control: form.control, name: 'tcpHttpVersion' });
  const mieruTransport = useWatch({ control: form.control, name: 'mieruTransport' });
  const tlsMode = Number(useWatch({ control: form.control, name: 'tlsMode' }));
  const echEnabled = useWatch({ control: form.control, name: 'echEnabled' });
  const vlessEncryptionEnabled = useWatch({ control: form.control, name: 'vlessEncryptionEnabled' });
  const hyObfsOpen = useWatch({ control: form.control, name: 'hyObfsOpen' });
  const selectedGroups = useWatch({ control: form.control, name: 'groupIds' });
  const selectedRoutes = useWatch({ control: form.control, name: 'routeIds' });
  // Round-25 form1e/5 (`round25_nodeform_field_restore`):
  // stored enum values outside the offered lists render
  // as an explicit extra option (k238) instead of the
  // select silently showing the first/blank entry; dirty
  // tags/group elements and dirty inner values are
  // listed loudly since they are preserved on save.
  const storedDefaults = editingNode ? buildDefaultValues(editingNode) : null;
  const storedOption = (
    field: keyof NodeFormValues,
    options: string[],
  ) => {
    if (!storedDefaults) return null;
    const raw = storedDefaults[field];
    const value = raw === null || raw === undefined ? '' : String(raw);
    if (!value || options.includes(value)) return null;
    return (
      <option value={value}>{t('nodeForm.k238', { v0: value })}</option>
    );
  };
  const dirtyPreservedList = editingNode
    ? [
        ...editingNode.tags
          .filter((tg) => tg !== tg.trim() || tg.includes(',') || tg === '')
          .map((tg) => `tag=${JSON.stringify(tg)}`),
        ...editingNode.group_ids
          .filter((g) => strictGroupId(g) === null)
          .map((g) => `group_id=${JSON.stringify(g)}`),
      ]
    : [];
  const dirtyInnerList = (() => {
    if (!editingNode) return [] as string[];
    const ps = readObj(editingNode.protocol_settings);
    const out: string[] = [];
    const check = (label: string, value: unknown, ok: boolean) => {
      if (value !== undefined && !ok) {
        out.push(`${label}=${JSON.stringify(value)}`);
      }
    };
    // Round-28 C28-P2-1: float numbers (version 2.5,
    // tls 1.5, max_streams 1.5) display as fallback too.
    const num = (v: unknown) =>
      (typeof v === 'number' && Number.isInteger(v)) ||
      (typeof v === 'string' && /^-?\d+$/.test(v));
    check('version', ps.version, num(ps.version));
    const bw = readObj(ps.bandwidth);
    // Round-29 C29-P2-2 (`round29_dirty_value_ranges`):
    // negative bandwidth / out-of-range ports display
    // as-is but cannot be valid; list them.
    const numIn = (v: unknown, lo: number, hi: number) =>
      num(v) && Number(v) >= lo && Number(v) <= hi;
    check('bandwidth.up', bw.up, numIn(bw.up, 0, Number.MAX_SAFE_INTEGER));
    check('bandwidth.down', bw.down, numIn(bw.down, 0, Number.MAX_SAFE_INTEGER));
    check('hop_interval', ps.hop_interval, numIn(ps.hop_interval, 0, Number.MAX_SAFE_INTEGER));
    const tlsObj = readObj(ps.tls);
    const tlsSettings = readObj(ps.tls_settings);
    // Round-28 C28-P2-1: alpn/padding checked once via
    // the strArray checks below (was listed twice).
    const obfs = readObj(ps.obfs);
    check('obfs.open', obfs.open, typeof obfs.open === 'boolean');
    // Round-26 C26-P2-1 (`round26_dirty_inner_list_full`):
    // the round-25 list checked only 8 items. Cover every
    // dirty family the form displays as a fallback:
    // non-object containers (editing a field inside one
    // rebuilds it from the edited fields -- k243 says so),
    // dirty mode/bool/number leaves, mux unknown keys and
    // cert dirt. Unedited values still carry back verbatim.
    const isObj = (v: unknown) =>
      typeof v === 'object' && v !== null && !Array.isArray(v);
    const bool = (v: unknown) => typeof v === 'boolean';
    for (const key of [
      'network_settings', 'tls_settings', 'reality_settings',
      'utls', 'encryption', 'bandwidth', 'obfs', 'multiplex',
    ] as const) {
      check(key, ps[key], isObj(ps[key]));
    }
    if (!['hysteria', 'tuic', 'anytls'].includes(editingNode.type)) {
      check(
        'tls',
        ps.tls,
        num(ps.tls) && [0, 1, 2].includes(Number(ps.tls)),
      );
    } else {
      check('tls', ps.tls, isObj(ps.tls));
    }
    const reality = readObj(ps.reality_settings);
    check('reality_settings.server_port', reality.server_port, num(reality.server_port) && Number(reality.server_port) >= 1 && Number(reality.server_port) <= 65535);
    check('reality_settings.allow_insecure', reality.allow_insecure, bool(reality.allow_insecure));
    const mux = readObj(ps.multiplex);
    check('multiplex.enabled', mux.enabled, bool(mux.enabled));
    check('multiplex.padding', mux.padding, bool(mux.padding));
    check('multiplex.protocol', mux.protocol, typeof mux.protocol === 'string');
    for (const key of ['max_connections', 'min_streams', 'max_streams'] as const) {
      check(`multiplex.${key}`, mux[key], num(mux[key]));
    }
    const muxAllowed = editingNode.type === 'anytls'
      ? ['enabled', 'max_streams']
      : ['enabled', 'protocol', 'max_connections', 'min_streams', 'max_streams', 'padding'];
    for (const key of Object.keys(mux)) {
      if (!muxAllowed.includes(key)) {
        out.push(`multiplex.${key}=${JSON.stringify(mux[key])}`);
      }
    }
    const utls = readObj(ps.utls);
    check('utls.enabled', utls.enabled, bool(utls.enabled));
    const encryption = readObj(ps.encryption);
    check('encryption.enabled', encryption.enabled, bool(encryption.enabled));
    for (const [parentName, parent] of [
      ['tls_settings', tlsSettings],
      ['tls', tlsObj],
    ] as const) {
      check(`${parentName}.ech`, parent.ech, isObj(parent.ech));
      const ech = readObj(parent.ech);
      check(`${parentName}.ech.enabled`, ech.enabled, bool(ech.enabled));
    }
    check('obfs.type', obfs.type, typeof obfs.type === 'string');
    const cert = editingNode.cert_config;
    check('cert_config', cert, cert === null || isObj(cert));
    const certObj = readObj(cert);
    check('cert_config.http_port', certObj.http_port, num(certObj.http_port) && Number(certObj.http_port) >= 1 && Number(certObj.http_port) <= 65535);
    check(
      'cert_config.dns_env',
      certObj.dns_env,
      typeof certObj.dns_env === 'string' || isObj(certObj.dns_env),
    );
    // Round-27 C27-P2-1 (`round27_dirty_lists_full`): the
    // remaining display-fallback families -- dirty bools
    // shown as off, non-string leaves shown as
    // stringified/blank/default, array non-string elements
    // shown String()-mapped, non-object nested containers.
    const str = (v: unknown) => typeof v === 'string';
    check('tls_settings.allow_insecure', tlsSettings.allow_insecure, bool(tlsSettings.allow_insecure));
    check('tls.allow_insecure', tlsObj.allow_insecure, bool(tlsObj.allow_insecure));
    check('tls_settings.server_name', tlsSettings.server_name, str(tlsSettings.server_name));
    check('tls.server_name', tlsObj.server_name, str(tlsObj.server_name));
    check(
      'reality_settings.support_x25519mlkem768',
      reality.support_x25519mlkem768,
      bool(reality.support_x25519mlkem768),
    );
    check(
      'reality_settings.support-x25519mlkem768',
      reality['support-x25519mlkem768'],
      bool(reality['support-x25519mlkem768']),
    );
    for (const key of [
      'server_name', 'dest', 'private_key', 'public_key', 'short_id',
      'spider_x', 'spiderX', 'mldsa65Seed', 'mldsa65_seed',
      'mldsa65Verify', 'mldsa65_verify', 'pqv',
    ] as const) {
      check(`reality_settings.${key}`, reality[key], str(reality[key]));
    }
    check('utls.fingerprint', utls.fingerprint, str(utls.fingerprint));
    check('encryption.encryption', encryption.encryption, str(encryption.encryption));
    check('encryption.decryption', encryption.decryption, str(encryption.decryption));
    for (const [parentName, parent] of [
      ['tls_settings', tlsSettings],
      ['tls', tlsObj],
    ] as const) {
      const ech = readObj(parent.ech);
      check(`${parentName}.ech.config`, ech.config, str(ech.config));
      check(`${parentName}.ech.key`, ech.key, str(ech.key));
    }
    for (const key of [
      'cipher', 'congestion_control', 'udp_relay_mode',
      'transport', 'traffic_pattern',
    ] as const) {
      check(key, ps[key], str(ps[key]));
    }
    // Round-28 C28-P2-1: plugin/plugin_opts/flow null is
    // the form's own saved shape, not dirt.
    for (const key of ['plugin', 'plugin_opts', 'flow'] as const) {
      check(key, ps[key], ps[key] === null || str(ps[key]));
    }
    check(
      'network',
      ps.network,
      str(ps.network) &&
        ['tcp', 'ws', 'grpc', 'h2', 'httpupgrade', 'xhttp', 'kcp', 'quic'].includes(
          ps.network as string,
        ),
    );
    const strArray = (v: unknown) =>
      Array.isArray(v) && v.every((e) => typeof e === 'string');
    // Round-29: alpn joins with ',' for display; empty or
    // comma-bearing elements collapse on save -- list.
    const alpnArray = (v: unknown) =>
      Array.isArray(v) &&
      v.every((e) => typeof e === 'string' && e !== '' && !e.includes(','));
    check('tls_settings.alpn[]', tlsSettings.alpn, alpnArray(tlsSettings.alpn));
    check('tls.alpn[]', tlsObj.alpn, alpnArray(tlsObj.alpn));
    check('alpn[]', ps.alpn, alpnArray(ps.alpn));
    check('padding_scheme[]', ps.padding_scheme, strArray(ps.padding_scheme));
    const netSettings = readObj(ps.network_settings);
    check('network_settings.header', netSettings.header, isObj(netSettings.header));
    check('network_settings.headers', netSettings.headers, isObj(netSettings.headers));
    const tcpHeader = readObj(netSettings.header);
    check('network_settings.header.request', tcpHeader.request, isObj(tcpHeader.request));
    const tcpRequest = readObj(tcpHeader.request);
    check(
      'network_settings.header.request.headers',
      tcpRequest.headers,
      isObj(tcpRequest.headers),
    );
    for (const key of ['path', 'serviceName', 'mode'] as const) {
      check(`network_settings.${key}`, netSettings[key], str(netSettings[key]));
    }
    check(
      'network_settings.host',
      netSettings.host,
      str(netSettings.host) ||
        (Array.isArray(netSettings.host) &&
          netSettings.host.every((e) => str(e))),
    );
    check('obfs.password', obfs.password, str(obfs.password));
    if (obfs.type === '') {
      out.push('obfs.type=""');
    }
    for (const key of [
      'cert_mode', 'mode', 'domain', 'cert_domain', 'email',
      'dns_provider', 'cert_file', 'key_file', 'cert_content',
      'key_content',
    ] as const) {
      check(`cert_config.${key}`, certObj[key], str(certObj[key]));
    }
    // Round-28 C28-P2-1 (`round28_dirty_inner_list_shape`):
    // header values, xhttp extra, finalmask and tcp
    // header leaves that display String()-ified / raw.
    const headerValueOk = (v: unknown) =>
      str(v) || (Array.isArray(v) && v.every((e) => str(e)));
    if (isObj(netSettings.headers)) {
      for (const [k, v] of Object.entries(netSettings.headers as Record<string, unknown>)) {
        check(`network_settings.headers.${k}`, v, headerValueOk(v));
      }
    }
    if (isObj(tcpRequest.headers)) {
      for (const [k, v] of Object.entries(tcpRequest.headers as Record<string, unknown>)) {
        check(
          `network_settings.header.request.headers.${k}`,
          v,
          headerValueOk(v),
        );
      }
    }
    check('network_settings.extra', netSettings.extra, isObj(netSettings.extra));
    check('finalmask', ps.finalmask, ps.finalmask === null || isObj(ps.finalmask));
    check('network_settings.header.type', tcpHeader.type, str(tcpHeader.type));
    check(
      'network_settings.header.request.version',
      tcpRequest.version,
      str(tcpRequest.version),
    );
    check(
      'network_settings.header.request.method',
      tcpRequest.method,
      str(tcpRequest.method),
    );
    check(
      'network_settings.header.request.path',
      tcpRequest.path,
      headerValueOk(tcpRequest.path),
    );
    if (isObj(certObj.dns_env)) {
      for (const [k, v] of Object.entries(certObj.dns_env as Record<string, unknown>)) {
        check(`cert_config.dns_env.${k}`, v, str(v));
      }
    }
    // Round-29 C29-P2-2: xhttp extra inner headers --
    // a non-string Host inside extra.headers was invisible
    // to the list (extra only checked isObj).
    const extraObj = readObj(netSettings.extra);
    check(
      'network_settings.extra.headers',
      extraObj.headers,
      isObj(extraObj.headers),
    );
    if (isObj(extraObj.headers)) {
      for (const [k, v] of Object.entries(extraObj.headers as Record<string, unknown>)) {
        check(`network_settings.extra.headers.${k}`, v, headerValueOk(v));
      }
    }
    // Round-30 C30-P2-1 (`round30_multi_host_preserve`):
    // multi-value / dual-source Host collapses in
    // single-string shapes (xhttp) -- list it explicitly.
    {
      const hosts = new Set<string>();
      const collect = (val: unknown) => {
        for (const item of Array.isArray(val) ? val : [val]) {
          if (typeof item === 'string' && item.trim()) hosts.add(item.trim());
        }
      };
      const hdrs = readObj(netSettings.headers);
      collect(netSettings.host); collect(hdrs.Host); collect(hdrs.host);
      if (hosts.size > 1) out.push(`network_settings.host=[${[...hosts].join(',')}]`);
    }
    // Round-29 C29-P2-2 (`round29_dirty_protocol_relevance`):
    // only list families this protocol's form actually
    // displays/edits. An SS node carrying garbage
    // tls/network/version keys (preserved verbatim via
    // base spread) used to list all three as display
    // fallbacks the UI never shows.
    const T = editingNode.type;
    const inSet = (set: string[]) => set.includes(T);
    const transport = inSet(['vmess', 'vless', 'trojan']);
    const tlsModeP = inSet(['vmess', 'vless', 'trojan', 'socks', 'http']);
    const tlsObjP = inSet(['hysteria', 'tuic', 'anytls']);
    const relevant = (label: string): boolean => {
      if (label.startsWith('cert_config') || label === 'finalmask') return true;
      if (label === 'version') return inSet(['hysteria', 'tuic', 'socks']);
      if (label.startsWith('bandwidth') || label === 'hop_interval' || label.startsWith('obfs'))
        return T === 'hysteria';
      if (label === 'network') return transport || T === 'socks';
      if (label.startsWith('network_settings')) return transport;
      if (label === 'tls') return tlsModeP || tlsObjP;
      // Round-30 C30-P2-3 (`round30_ech_relevance`):
      // ECH switch shows for tlsModeP (incl. socks/http)
      // and hysteria only -- not tuic/anytls.
      if (label.startsWith('tls_settings')) return tlsModeP;
      if (label.startsWith('tls.'))
        return tlsObjP && !(label.includes('.ech') && T !== 'hysteria');
      if (label.startsWith('reality_settings')) return inSet(['vless', 'trojan']);
      if (label.startsWith('multiplex')) return inSet(['vmess', 'vless', 'trojan', 'anytls']);
      if (label.startsWith('utls')) return inSet(['vmess', 'vless', 'trojan', 'anytls']);
      if (label.startsWith('encryption') || label === 'flow') return T === 'vless';
      if (label === 'cipher' || label.startsWith('plugin')) return T === 'shadowsocks';
      if (label === 'congestion_control' || label === 'udp_relay_mode') return T === 'tuic';
      if (label === 'transport' || label === 'traffic_pattern') return T === 'mieru';
      if (label === 'alpn[]') return T === 'tuic';
      if (label === 'padding_scheme[]') return T === 'anytls';
      return true;
    };
    return out.filter((entry) => relevant(entry.split('=')[0]));
  })();
  const muxUnknownKeys = (() => {
    if (!editingNode) return [] as string[];
    const mux = readObj(readObj(editingNode.protocol_settings).multiplex);
    const allowed = editingNode.type === 'anytls'
      ? ['enabled', 'max_streams']
      : ['enabled', 'protocol', 'max_connections', 'min_streams', 'max_streams', 'padding'];
    return Object.keys(mux).filter((k) => !allowed.includes(k));
  })();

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
  const rateTimeEnabled = useWatch({ control: form.control, name: 'rateTimeEnable' });
  const muxEnabled = useWatch({ control: form.control, name: 'muxEnabled' });
  const vlessFlow = useWatch({ control: form.control, name: 'vlessFlow' });
  const visionFlow = typeof vlessFlow === 'string' && vlessFlow.startsWith('xtls-rprx-vision');
  const certMode = useWatch({ control: form.control, name: 'certMode' });
  const certDnsProvider = useWatch({ control: form.control, name: 'certDnsProvider' });
  const ssPlugin = useWatch({ control: form.control, name: 'ssPlugin' });
  const realitySupportX25519Mlkem768 = useWatch({ control: form.control, name: 'realitySupportX25519Mlkem768' });
  const tlsAllowInsecure = useWatch({ control: form.control, name: 'tlsAllowInsecure' });
  const showNode = useWatch({ control: form.control, name: 'show' });
  const enabledNode = useWatch({ control: form.control, name: 'enabled' });
  const muxPadding = useWatch({ control: form.control, name: 'muxPadding' });
  const muxMaxConnections = Number(useWatch({ control: form.control, name: 'muxMaxConnections' })) || 0;
  const muxMinStreams = Number(useWatch({ control: form.control, name: 'muxMinStreams' })) || 0;
  const muxMaxStreams = Number(useWatch({ control: form.control, name: 'muxMaxStreams' })) || 0;
  const muxStreamsSet = muxMinStreams > 0 || muxMaxStreams > 0;
  // dns_env holds provider secrets: masked by default (CSS text-security),
  // eye toggle reveals the plaintext for editing. The form value itself
  // is untouched either way.
  const [certDnsEnvVisible, setCertDnsEnvVisible] = useState(false);

  // Round-8 C8-P1-2: key generation is async; if the drawer was
  // closed/reopened for another node meanwhile, the result must
  // not write into the new node's form (key cross-write).
  const drawerIdentity = () => populatedForRef.current;
  const echMutation = useMutation({
    mutationFn: async (vars: { domain: string; forKey: string | null }) => {
      const domain = vars.domain;
      return unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/manage/generateEchKey', {
          params: {
            path: adminPathParams(),
            query: { public_name: domain },
          },
        }),
      );
    },
    onSuccess: (pair, vars) => {
      if (!open || drawerIdentity() !== vars.forKey) return;
      const domain = vars.domain;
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
    mutationFn: async (vars: { auth: 'mlkem768' | 'x25519'; forKey: string | null }) => {
      const auth = vars.auth;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/generateVlessenc', {
          params: { path: adminPathParams() },
          body: { auth },
        }),
      );
    },
    onSuccess: (pair, vars) => {
      if (!open || drawerIdentity() !== vars.forKey) return;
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
      runDrawerWrite(() => vlessencMutation.mutateAsync({ auth: vlessencAuth, forKey: drawerIdentity() }));
    }
  };

  const saveMutation = useMutation({
    mutationFn: async ({ values }: { values: NodeFormValues; session: number }) => {
      const defaultsForPreserve = editingNode ? buildDefaultValues(editingNode) : null;
      // Round-23: untouched tags/group selection round-trip
      // verbatim (comma tags, dirty group_ids); only an
      // edited field re-serializes.
      // Round-24 form1: editing tags/groups preserves
      // unrepresentable dirty elements verbatim (comma /
      // spaced / empty tags; dirty group_ids) instead of
      // silently deleting them.
      const dirtyTags = editingNode
        ? editingNode.tags.filter(
            (tg) => tg !== tg.trim() || tg.includes(',') || tg === '',
          )
        : [];
      const tags =
        editingNode && defaultsForPreserve && values.tagsText === defaultsForPreserve.tagsText
          ? editingNode.tags
          : [
              ...values.tagsText
                .split(',')
                .map((t) => t.trim())
                .filter(Boolean),
              ...dirtyTags,
            ];
      const dirtyGroupIds = editingNode
        ? editingNode.group_ids.filter((g) => strictGroupId(g) === null)
        : [];
      const groupIdsOut =
        editingNode &&
        defaultsForPreserve &&
        JSON.stringify(values.groupIds) === JSON.stringify(defaultsForPreserve.groupIds)
          ? editingNode.group_ids
          : [...values.groupIds, ...dirtyGroupIds];
      const preserveExisting = editingNode?.type === values.serverType;
      const protocolSettings = serializeProtocolSettings(
        values,
        editingNode?.protocol_settings,
        preserveExisting,
        defaultsForPreserve,
      );
      const customOutbounds =
        editingNode &&
        defaultsForPreserve &&
        values.customOutboundsText === defaultsForPreserve.customOutboundsText
          ? (editingNode.custom_outbounds ?? null)
          : parseOptionalJson(values.customOutboundsText, t('nodeForm.k014'), 'array');
      const customRoutes =
        editingNode &&
        defaultsForPreserve &&
        values.customRoutesText === defaultsForPreserve.customRoutesText
          ? (editingNode.custom_routes ?? null)
          : parseOptionalJson(values.customRoutesText, t('nodeForm.k015'), 'array');
      // Round-22 C22-P2-1 (`round22_nodeform_preserve_top`):
      // turning the dynamic-rate switch off used to clear
      // stored rules on save. Unchanged rules round-trip
      // verbatim (extra keys / dirty shapes included, switch
      // on or off); only edited rules are re-serialized.
      const storedRateRanges = editingNode?.rate_time_ranges ?? null;
      const rateRulesUnchanged =
        JSON.stringify(values.rateTimeRules) ===
        JSON.stringify(readRateRules(storedRateRanges));
      const rateTimeRangesOut: unknown = rateRulesUnchanged
        ? storedRateRanges
        : values.rateTimeRules.map((r) => {
            const start = r.start.trim();
            const end = r.end.trim();
            const rateRaw = r.rate.trim();
            // C15-P2-7 (`round15_rate_rule_strict`): same strict
            // decimal as main rate (0 = explicit free window is
            // allowed, but 0x10/1abc/1e3 never parse), HH:mm times.
            const hhmm = /^([01]\d|2[0-3]):[0-5]\d$/;
            if (!hhmm.test(start)) throw new Error(t('nodeForm.k182'));
            if (!hhmm.test(end) && end !== '24:00') throw new Error(t('nodeForm.k183'));
            if (!/^\d+(\.\d+)?$/.test(rateRaw)) throw new Error(t('nodeForm.k184'));
            const rate = Number(rateRaw);
            if (!Number.isFinite(rate) || rate < 0 || rate > 1000) {
              throw new Error(t('nodeForm.k184'));
            }
            return { start, end, rate };
          });
      const transferEnable = editingNode && values.transferLimitGb ===
        bytesToGbString(editingNode.transfer_enable ?? undefined)
          ? (editingNode.transfer_enable ?? null)
          : gbStringToBytes(values.transferLimitGb);
      // TLS certificate config: issuance + renewal live in xbnode; the panel
      // only stores `cert_config` and forwards it with the node config.
      // `dns_env` must be an OBJECT (`map[string]string` in xbnode).
      const buildCertConfig = (
    editedCertFields?: ReadonlySet<string>,
  ): Record<string, unknown> | null => {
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
          // Round-25 form1d: untouched dns_env is never
          // parsed (a stored bad line blocked editing
          // domain); the merge below only copies edited
          // fields, so the placeholder never lands.
          const dnsEnv =
            !editedCertFields || editedCertFields.has('certDnsEnv')
              ? parseDnsEnvLines(values.certDnsEnv)
              : {};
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
        if (mode !== 'content') {
          // Round-22 (`round22_nodeform_preserve_top`): an
          // unknown stored mode round-trips verbatim while
          // untouched; inventing a new unknown mode is a
          // loud error, never a silent clear.
          const storedCert = readObj(editingNode?.cert_config);
          const storedMode =
            readStr(storedCert, 'cert_mode', '') || readStr(storedCert, 'mode', '');
          // Round-24 form1: unknown mode + edited cert field
          // must not save-success-swallow the edit.
          if (editingNode && storedMode === mode) {
            throw new Error(t('nodeForm.k241'));
          }
          throw new Error(`cert_mode: ${mode}`);
        }
        // content: PEM pasted in the panel, pushed to the node as-is.
        return {
          cert_mode: 'content',
          domain,
          cert_content: values.certContent.trim(),
          key_content: values.certKeyContent.trim(),
        };
      };
      // Round-22 (`round22_nodeform_preserve_top`): cert
      // fields untouched -> stored cert_config verbatim
      // (legacy `mode` shape included, byte-for-byte);
      // edited with the same mode -> merge so stored extra
      // keys survive; a mode switch rebuilds cleanly.
      const certConfig = ((): unknown => {
        if (!editingNode) return buildCertConfig();
        const defaults = buildDefaultValues(editingNode);
        const certFields = [
          'certMode',
          'certDomain',
          'certEmail',
          'certHttpPort',
          'certDnsProvider',
          'certDnsEnv',
          'certFilePath',
          'certKeyPath',
          'certContent',
          'certKeyContent',
        ] as const;
        const storedCert = readObj(editingNode.cert_config);
        // Round-23: untouched check BEFORE buildCertConfig --
        // dirty dns_env must not throw on a rename, and
        // none-with-extra-keys / non-object stored shapes
        // round-trip verbatim instead of clearing to null.
        if (certFields.every((f) => values[f] === defaults[f])) {
          return editingNode.cert_config ?? null;
        }
        const storedMode =
          readStr(storedCert, 'cert_mode', '') || readStr(storedCert, 'mode', '');
        if (values.certMode === 'none' || !values.certMode) {
          if (storedMode === 'none' || storedMode === '') {
            // Round-24 form1: none mode + edited cert field
            // (e.g. domain) previously saved successfully
            // and swallowed the edit. Loud now.
            throw new Error(t('nodeForm.k241'));
          }
          return null;
        }
        const editedCertFields = new Set(
          certFields.filter((f) => values[f] !== defaults[f]),
        );
        const built = buildCertConfig(
          storedMode === values.certMode ? editedCertFields : undefined,
        );
        if (built === null) return null;
        if (storedMode === values.certMode) {
          // Round-24 form1 field-level merge: only EDITED
          // cert fields overwrite; untouched dns_env
          // (non-string values, comments, spaces), provider
          // alias, email etc. stay verbatim.
          const merged: Record<string, unknown> = { ...storedCert };
          const fieldKeys: [string, string[]][] = [
            ['certDomain', ['domain']],
            ['certEmail', ['email']],
            ['certHttpPort', ['http_port']],
            ['certDnsProvider', ['dns_provider']],
            ['certDnsEnv', ['dns_env']],
            ['certFilePath', ['cert_file']],
            ['certKeyPath', ['key_file']],
            ['certContent', ['cert_content']],
            ['certKeyContent', ['key_content']],
          ];
          for (const [field, keys] of fieldKeys) {
            if (values[field as keyof typeof values] !== defaults[field as keyof typeof defaults]) {
              for (const k of keys) {
                if (k in built) merged[k] = built[k];
              }
            }
          }
          merged.cert_mode = built.cert_mode;
          delete merged.mode;
          if (values.certDomain !== defaults.certDomain) delete merged.cert_domain;
          return merged;
        }
        return built;
      })();

      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/save', {
          params: { path: adminPathParams() },
          body: {
            id: editingNode?.id ?? null,
            type: values.serverType,
            code: values.code.trim() || null,
            parent_id: values.parentId ? Number.parseInt(values.parentId, 10) : null,
            machine_id: values.machineId ? Number.parseInt(values.machineId, 10) : null,
            group_ids: groupIdsOut,
            route_ids: values.routeIds,
            name: values.name.trim(),
            rate: values.rate.trim(),
            rate_time_enable: values.rateTimeEnable,
            rate_time_ranges: rateRulesUnchanged
              ? (rateTimeRangesOut ?? null)
              : Array.isArray(rateTimeRangesOut) && rateTimeRangesOut.length === 0
                ? null
                : (rateTimeRangesOut ?? null),
            transfer_enable: transferEnable,
            tags,
            // Round-22 (`round22_nodeform_preserve_top`): the
            // form has no excludes/ips editor; echo the stored
            // values back instead of letting the save clear
            // them to null.
            excludes: editingNode?.excludes ?? null,
            ips: editingNode?.ips ?? null,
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
    onSuccess: (_data, vars) => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'nodes'] });
      // Round-14 drawer identity: only close if this save still
      // belongs to the current drawer session.
      if (vars.session === drawerSessionRef.current) onOpenChange(false);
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

  // Round-14 C14-P2-2: report save pending to the page mutex
  // under the drawer's own id (cleanup removes only this).
  useMutexPending(
    actionMutex ?? FALLBACK_MUTEX,
    'node-drawer-save',
    saveMutation.isPending,
  );
  // C16-P2-8 (`round16_node_gen_mutex`): ECH/VLESSENC key
  // generation joins the same mutex; submit/close must not
  // race a generation whose result would land after save.
  useMutexPending(
    actionMutex ?? FALLBACK_MUTEX,
    'node-drawer-ech',
    echMutation.isPending,
  );
  useMutexPending(
    actionMutex ?? FALLBACK_MUTEX,
    'node-drawer-vlessenc',
    vlessencMutation.isPending,
  );
  const generationPending = echMutation.isPending || vlessencMutation.isPending;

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
    serverType === 'vmess' ||
    serverType === 'vless' ||
    serverType === 'trojan' ||
    serverType === 'anytls';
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
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && (writing.current || actionMutex?.pendingRef.current || saveMutation.isPending || generationPending)) return;
        onOpenChange(next);
      }}
    >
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
              disabled={saveMutation.isPending || generationPending}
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
                {!SUPPORTED_NODE_PROTOCOLS.some((p) => p.value === serverType) && (
                  <ProtocolSelectItem value={serverType}>
                    <span className="flex items-center gap-2 font-mono text-xs">
                      <span
                        className="h-2.5 w-2.5 rounded-full shrink-0"
                        style={{ background: protocolColor(serverType) }}
                      />
                      {t('nodeForm.k238', { v0: serverType.toUpperCase() })}
                    </span>
                  </ProtocolSelectItem>
                )}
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
          onSubmit={form.handleSubmit((vals) => {
            if (!generationPending) runDrawerWrite(() => saveMutation.mutateAsync({ values: vals, session: drawerSessionRef.current }));
          })}
          className="w-full min-w-0 space-y-8"
        >
          {/* Round-17 C17-P2-1 (`round17_inflight_fieldset`):
              whole form frozen while saving or generating keys,
              so in-flight edits cannot be silently discarded
              or overwritten by the generation result. The
              advanced dialog entry sits inside, so it cannot
              open mid-save either. */}
          <fieldset
            disabled={saveMutation.isPending || generationPending}
            className="min-w-0 space-y-8"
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
                <Label htmlFor={fieldId('name')}>{t('nodeForm.k022')}<RequiredMark /></Label>
                <Input placeholder={t('nodeForm.k023')} id={fieldId('name')} {...form.register('name')} />
              </div>
              <div className="min-w-0 flex-[1] space-y-1.5">
                <Label htmlFor={fieldId('rate')}>{t('nodeForm.k028')}</Label>
                <div className="relative">
                  <Input placeholder="1.0" className="pr-6 tabular-nums" id={fieldId('rate')} {...form.register('rate')} />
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
                        <Label htmlFor={fieldId(`rateTimeRules.${index}.start`)}>{t('nodeForm.k170')}</Label>
                        <Input
                          type="time"
                          className="tabular-nums"
                          id={fieldId(`rateTimeRules.${index}.start`)} {...form.register(`rateTimeRules.${index}.start`)}
                        />
                      </div>
                      <div className="min-w-0 space-y-1">
                        <Label htmlFor={fieldId(`rateTimeRules.${index}.end`)}>{t('nodeForm.k171')}</Label>
                        <Input
                          type="time"
                          className="tabular-nums"
                          id={fieldId(`rateTimeRules.${index}.end`)} {...form.register(`rateTimeRules.${index}.end`)}
                        />
                      </div>
                      <div className="min-w-0 space-y-1">
                        <Label htmlFor={fieldId(`rateTimeRules.${index}.rate`)}>{t('nodeForm.k172')}</Label>
                        <Input
                          placeholder="2.0"
                          className="tabular-nums"
                          id={fieldId(`rateTimeRules.${index}.rate`)} {...form.register(`rateTimeRules.${index}.rate`)}
                        />
                      </div>
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon"
                        onClick={() => rateTimeRulesField.remove(index)}
                        aria-label={t('common.delete')}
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
              <Label htmlFor={fieldId('transferLimitGb')}>{t('nodeForm.k174')}</Label>
              <Input
                placeholder="0"
                className="tabular-nums"
                id={fieldId('transferLimitGb')} {...form.register('transferLimitGb')}
              />
              <p className="text-[11px] text-secondary">{t('nodeForm.k175')}</p>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={fieldId('code')}>{t('nodeForm.k029')}</Label>
              <Input placeholder="hk-01" id={fieldId('code')} {...form.register('code')} />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={fieldId('tagsText')}>{t('nodeForm.k030')}</Label>
              <Input placeholder={t('nodeForm.k031')} id={fieldId('tagsText')} {...form.register('tagsText')} />
              {dirtyPreservedList.length > 0 && (
                <p className="text-[11px] text-amber-600 dark:text-amber-400">
                  {t('nodeForm.k242', { v0: dirtyPreservedList.join(', ') })}
                </p>
              )}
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
                        aria-pressed={active}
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
              <Label htmlFor={fieldId('machineId')}>{t('nodeForm.k034')}</Label>
              <Select id={fieldId('machineId')} {...form.register('machineId')}>
                      {storedOption('machineId', ['', ...machines.map((m) => String(m.id))])}
                <option value="">{t('nodeForm.k035')}</option>
                {machines.map((m) => (
                  <option key={m.id} value={String(m.id)}>
                    #{m.id} {m.name}
                  </option>
                ))}
              </Select>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={fieldId('host')}>{t('nodeForm.k024')}<RequiredMark /></Label>
              <Input placeholder="hk1.example.com" id={fieldId('host')} {...form.register('host')} />
            </div>

            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor={fieldId('port')}>{t('nodeForm.k025')}<RequiredMark /></Label>
                <Input
                  placeholder={t('nodeForm.k026')}
                  className="tabular-nums"
                  id={fieldId('port')} {...form.register('port')}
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
                <Label htmlFor={fieldId('serverPort')}>{t('nodeForm.k027')}</Label>
                <Input
                  type="number"
                  className="tabular-nums"
                  id={fieldId('serverPort')} {...form.register('serverPort')}
                />
              </div>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={fieldId('parentId')}>{t('nodeForm.k032')}</Label>
              <Select id={fieldId('parentId')} {...form.register('parentId')}>
                      {storedOption('parentId', ['', ...parentOptions.map((n) => String(n.id))])}
                <option value="">{t('nodeForm.k033')}</option>
                {parentOptions.map((n) => (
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
                        aria-pressed={active}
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
            {dirtyInnerList.length > 0 && (
              <p className="text-[11px] text-amber-600 dark:text-amber-400">
                {t('nodeForm.k243', { v0: dirtyInnerList.join(', ') })}
              </p>
            )}

            {/* 1. Shadowsocks */}
            {serverType === 'shadowsocks' && (
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('ssCipher')}>{t('nodeForm.k040')}</Label>
                  <Select id={fieldId('ssCipher')} {...form.register('ssCipher')}>
                      {storedOption('ssCipher', ['2022-blake3-aes-128-gcm', '2022-blake3-aes-256-gcm', '2022-blake3-chacha20-poly1305', 'aes-128-gcm', 'aes-256-gcm', 'chacha20-ietf-poly1305'])}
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
                  <Label htmlFor={fieldId('ssPlugin')}>{t('nodeForm.k041')}</Label>
                  <Select id={fieldId('ssPlugin')} {...form.register('ssPlugin')}>
                      {storedOption('ssPlugin', ['', 'obfs', 'v2ray-plugin', 'shadow-tls', 'restls'])}
                    <option value="">{t('nodeForm.k042')}</option>
                    <option value="obfs">simple-obfs</option>
                    <option value="v2ray-plugin">v2ray-plugin</option>
                    <option value="shadow-tls">shadow-tls</option>
                    <option value="restls">restls</option>
                  </Select>
                </div>

                {ssPlugin && (
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label htmlFor={fieldId('ssPluginOpts')}>{t('nodeForm.k043')}</Label>
                    <Input
                      placeholder="obfs=http;obfs-host=www.bing.com"
                      className="font-mono"
                      id={fieldId('ssPluginOpts')} {...form.register('ssPluginOpts')}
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
                    <Label htmlFor={fieldId('vlessFlow')}>{t('nodeForm.k044')}</Label>
                    <Select id={fieldId('vlessFlow')} {...form.register('vlessFlow')}>
                      {storedOption('vlessFlow', ['', 'xtls-rprx-vision', 'xtls-rprx-vision-udp443'])}
                      <option value="">{t('nodeForm.k045')}</option>
                      <option value="xtls-rprx-vision" disabled={muxEnabled}>xtls-rprx-vision (TCP + Reality/TLS)</option>
                      <option value="xtls-rprx-vision-udp443" disabled={muxEnabled}>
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
                        aria-label={t('nodeForm.k125')}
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
                        disabled={vlessencMutation.isPending || saveMutation.isPending}
                        onClick={() => { if (!saveMutation.isPending) handleVlessencGenerate(); }}
                      >
                        <Sparkles className="h-3.5 w-3.5 text-brand" />
                        <span>{t('nodeForm.k124')}</span>
                      </Button>
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={fieldId('vlessEncryption')}>{t('nodeForm.k049')}</Label>
                      <Input
                        className="font-mono text-xs"
                        placeholder="mlkem768x25519plus.native.0rtt...."
                        id={fieldId('vlessEncryption')} {...form.register('vlessEncryption')}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={fieldId('vlessDecryption')}>{t('nodeForm.k050')}</Label>
                      <Input
                        className="font-mono text-xs"
                        placeholder="mlkem768x25519plus.native.600s...."
                        id={fieldId('vlessDecryption')} {...form.register('vlessDecryption')}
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
                    <Label htmlFor={fieldId('network')}>{t('nodeForm.k051')}</Label>
                    <Select id={fieldId('network')} {...form.register('network')}>
                      {storedOption('network', ['tcp', 'ws', 'grpc', 'h2', 'httpupgrade', 'xhttp'])}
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
                          <Label htmlFor={fieldId('wsPath')}>{t('nodeForm.k052')}</Label>
                          <RandomPathButton
                            onGenerate={() =>
                              form.setValue('wsPath', generateTransportPath(), {
                                shouldDirty: true,
                                shouldTouch: true,
                              })
                            }
                          />
                        </div>
                        <Input placeholder="/assets/a1b2c3d4e5f6" className="font-mono" autoCapitalize="off" autoCorrect="off" spellCheck={false} id={fieldId('wsPath')} {...form.register('wsPath')} />
                      </div>
                      <div className="space-y-1.5">
                        <Label htmlFor={fieldId('wsHost')}>{t('nodeForm.k053')}</Label>
                        <Input
                          placeholder="cdn.example.com"
                          className="font-mono"
                          autoCapitalize="off" autoCorrect="off" spellCheck={false} id={fieldId('wsHost')} {...form.register('wsHost')}
                        />
                      </div>
                    </>
                  )}

                  {network === 'grpc' && (
                    <div className="space-y-1.5 sm:col-span-2">
                      <Label htmlFor={fieldId('grpcServiceName')}>gRPC ServiceName</Label>
                      <Input
                        placeholder="grpc"
                        className="font-mono"
                        id={fieldId('grpcServiceName')} {...form.register('grpcServiceName')}
                      />
                    </div>
                  )}
                </div>

                {/* TCP + HTTP camouflage header (original `tcp-http` preset). */}
                {network === 'tcp' && (
                  <div className="space-y-3 rounded-xl border border-border bg-subtle/25 p-4">
                    <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                      <div className="space-y-1.5">
                        <Label htmlFor={fieldId('tcpHeaderType')}>{t('nodeForm.k216')}</Label>
                        <Select id={fieldId('tcpHeaderType')} {...form.register('tcpHeaderType')}>
                          {!['none', 'http'].includes(tcpHeaderType) && (
                            <option value={tcpHeaderType}>
                              {t('nodeForm.k238', { v0: tcpHeaderType })}
                            </option>
                          )}
                          <option value="none">{t('nodeForm.k224')}</option>
                          <option value="http">{t('nodeForm.k225')}</option>
                        </Select>
                      </div>
                      {tcpHeaderType === 'http' && (
                        <>
                          <div className="space-y-1.5">
                            <Label htmlFor={fieldId('tcpHttpHost')}>{t('nodeForm.k217')}</Label>
                            <Input
                              placeholder="www.example.com"
                              className="font-mono"
                              autoCapitalize="off" autoCorrect="off" spellCheck={false} id={fieldId('tcpHttpHost')} {...form.register('tcpHttpHost')}
                            />
                          </div>
                          <div className="space-y-1.5">
                            <div className="flex items-center justify-between gap-2">
                              <Label htmlFor={fieldId('tcpHttpPath')}>{t('nodeForm.k218')}</Label>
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
                              autoCapitalize="off" autoCorrect="off" spellCheck={false} id={fieldId('tcpHttpPath')} {...form.register('tcpHttpPath')}
                            />
                          </div>
                          <div className="space-y-1.5">
                            <Label htmlFor={fieldId('tcpHttpMethod')}>{t('nodeForm.k219')}</Label>
                            <Select id={fieldId('tcpHttpMethod')} {...form.register('tcpHttpMethod')}>
                              {!['GET', 'POST', 'HEAD'].includes(tcpHttpMethod) && (
                                <option value={tcpHttpMethod}>
                                  {t('nodeForm.k238', { v0: tcpHttpMethod })}
                                </option>
                              )}
                              <option value="GET">GET</option>
                              <option value="POST">POST</option>
                              <option value="HEAD">HEAD</option>
                            </Select>
                          </div>
                          <div className="space-y-1.5">
                            <Label htmlFor={fieldId('tcpHttpVersion')}>{t('nodeForm.k220')}</Label>
                            <Select id={fieldId('tcpHttpVersion')} {...form.register('tcpHttpVersion')}>
                              {!['1.1', '1.0'].includes(tcpHttpVersion) && (
                                <option value={tcpHttpVersion}>
                                  {t('nodeForm.k238', { v0: tcpHttpVersion })}
                                </option>
                              )}
                              <option value="1.1">1.1</option>
                              <option value="1.0">1.0</option>
                            </Select>
                          </div>
                          <div className="space-y-1.5 sm:col-span-2">
                            <Label htmlFor={fieldId('tcpHttpExtraHeadersText')}>{t('nodeForm.k221')}</Label>
                            <Textarea
                              rows={2}
                              className="font-mono text-xs"
                              placeholder="User-Agent: Mozilla/5.0"
                              id={fieldId('tcpHttpExtraHeadersText')} {...form.register('tcpHttpExtraHeadersText')}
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
                      <Label htmlFor={fieldId('xhttpMode')}>{t('nodeForm.k054')}</Label>
                      <Select id={fieldId('xhttpMode')} {...form.register('xhttpMode')}>
                      {storedOption('xhttpMode', ['auto', 'packet-up', 'stream-up', 'stream-one'])}
                        <option value="auto">{t('nodeForm.k055')}</option>
                        <option value="packet-up">{t('nodeForm.k056')}</option>
                        <option value="stream-up">{t('nodeForm.k057')}</option>
                        <option value="stream-one">{t('nodeForm.k058')}</option>
                      </Select>
                    </div>
                    <div className="space-y-1.5 sm:col-span-2">
                      <Label htmlFor={fieldId('xhttpExtraText')}>{t('nodeForm.k059')}</Label>
                      <Textarea
                        rows={3}
                        className="font-mono text-xs"
                        placeholder='{"noGRPCHeader":true,"xPaddingBytes":"100-1000","scMaxEachPostBytes":1000000}'
                        id={fieldId('xhttpExtraText')} {...form.register('xhttpExtraText')}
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
                  <Label htmlFor={fieldId('tlsMode')}>{t('nodeForm.k060')}</Label>
                  <Select id={fieldId('tlsMode')} {...form.register('tlsMode')}>
                      {storedOption('tlsMode', ['0', '1', '2'])}
                    {serverType !== 'trojan' && <option value={0}>{t('nodeForm.k061')}</option>}
                    <option value={1}>{t('nodeForm.k062')}</option>
                    {(serverType === 'vless' || serverType === 'trojan') && (
                      <option value={2}>{t('nodeForm.k063')}</option>
                    )}
                  </Select>
                </div>

                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('utlsFingerprint')}>{t('nodeForm.k064')}</Label>
                  <Select id={fieldId('utlsFingerprint')} {...form.register('utlsFingerprint')}>
                      {storedOption('utlsFingerprint', ['chrome', 'firefox', 'safari', 'ios', 'android', 'edge', '360', 'qq', 'random', 'randomized'])}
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
                    <Label htmlFor={fieldId('realityServerName')}>{t('nodeForm.k067')}</Label>
                    <Input
                      placeholder="www.microsoft.com"
                      id={fieldId('realityServerName')} {...form.register('realityServerName')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor={fieldId('realityServerPort')}>{t('nodeForm.k068')}</Label>
                    <Input
                      type="number"
                      className="tabular-nums"
                      id={fieldId('realityServerPort')} {...form.register('realityServerPort')}
                    />
                  </div>
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label htmlFor={fieldId('realityPrivateKey')}>{t('nodeForm.k069')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k070')}
                      id={fieldId('realityPrivateKey')} {...form.register('realityPrivateKey')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor={fieldId('realityPublicKey')}>{t('nodeForm.k071')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k072')}
                      id={fieldId('realityPublicKey')} {...form.register('realityPublicKey')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor={fieldId('realityShortId')}>Short ID (Hex)</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k073')}
                      id={fieldId('realityShortId')} {...form.register('realityShortId')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor={fieldId('realitySpiderX')}>{t('nodeForm.k074')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder="/"
                      id={fieldId('realitySpiderX')} {...form.register('realitySpiderX')}
                    />
                  </div>
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label htmlFor={fieldId('realityMldsa65Seed')}>{t('nodeForm.k075')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k076')}
                      id={fieldId('realityMldsa65Seed')} {...form.register('realityMldsa65Seed')}
                    />
                  </div>
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label htmlFor={fieldId('realityMldsa65Verify')}>{t('nodeForm.k077')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k078')}
                      id={fieldId('realityMldsa65Verify')} {...form.register('realityMldsa65Verify')}
                    />
                    <p className="text-[11px] text-secondary">
                      {t('nodeForm.k111')}
                    </p>
                  </div>
                  <div className="sm:col-span-2 pt-1">
                    <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                      <Switch
                        checked={realitySupportX25519Mlkem768}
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
                    <Label htmlFor={fieldId('hyVersion')}>{t('nodeForm.k079')}</Label>
                    <Select id={fieldId('hyVersion')} {...form.register('hyVersion')}>
                      {storedOption('hyVersion', ['2', '1'])}
                      <option value={2}>Hysteria 2</option>
                      <option value={1}>Hysteria 1</option>
                    </Select>
                  </div>
                  <div className="min-w-0 space-y-1.5">
                    <Label htmlFor={fieldId('hyUpMbps')}>{t('nodeForm.k080')}</Label>
                    <Input type="number" placeholder="0" id={fieldId('hyUpMbps')} {...form.register('hyUpMbps')} />
                  </div>
                  <div className="min-w-0 space-y-1.5">
                    <Label htmlFor={fieldId('hyDownMbps')}>{t('nodeForm.k081')}</Label>
                    <Input type="number" placeholder="0" id={fieldId('hyDownMbps')} {...form.register('hyDownMbps')} />
                  </div>
                  <div className="min-w-0 space-y-1.5">
                    <Label htmlFor={fieldId('hyHopInterval')}>{t('nodeForm.k082')}</Label>
                    <Input type="number" placeholder="0" id={fieldId('hyHopInterval')} {...form.register('hyHopInterval')} />
                  </div>
                </div>

                <div className="flex items-center justify-between border-t border-border pt-3">
                  <span className="text-xs font-medium text-foreground">
                    {t('nodeForm.k109')}
                  </span>
                  <Switch
                    checked={hyObfsOpen}
                    aria-label={t('nodeForm.k109')}
                    onCheckedChange={(v) => form.setValue('hyObfsOpen', v)}
                  />
                </div>

                {hyObfsOpen && (
                  <div className="flex items-end gap-2">
                    <div className="min-w-0 flex-1 space-y-1.5">
                      <Label htmlFor={fieldId('hyObfsPassword')}>{t('nodeForm.k083')}</Label>
                      <Input
                        className="font-mono"
                        id={fieldId('hyObfsPassword')} {...form.register('hyObfsPassword')}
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
                  <Label htmlFor={fieldId('tuicVersion')}>{t('nodeForm.k084')}</Label>
                  <Select id={fieldId('tuicVersion')} {...form.register('tuicVersion')}>
                      {storedOption('tuicVersion', ['5', '4'])}
                    <option value={5}>TUIC v5</option>
                    <option value={4}>TUIC v4</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('tuicCongestion')}>{t('nodeForm.k085')}</Label>
                  <Select id={fieldId('tuicCongestion')} {...form.register('tuicCongestion')}>
                      {storedOption('tuicCongestion', ['bbr', 'cubic', 'new_reno'])}
                    <option value="bbr">BBR</option>
                    <option value="cubic">Cubic</option>
                    <option value="new_reno">New Reno</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('tuicUdpRelayMode')}>{t('nodeForm.k086')}</Label>
                  <Select id={fieldId('tuicUdpRelayMode')} {...form.register('tuicUdpRelayMode')}>
                      {storedOption('tuicUdpRelayMode', ['native', 'quic'])}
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
                  <Label htmlFor={fieldId('anytlsPaddingText')}>{t('nodeForm.k087')}</Label>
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
                  id={fieldId('anytlsPaddingText')} {...form.register('anytlsPaddingText')}
                />
              </div>
            )}

            {/* 8a. SOCKS5 */}
            {serverType === 'socks' && (
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('socksVersion')}>{t('nodeForm.k181')}</Label>
                  <Select id={fieldId('socksVersion')} {...form.register('socksVersion')}>
                      {storedOption('socksVersion', ['5'])}
                    <option value={5}>SOCKS5</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('network')}>{t('nodeForm.k051')}</Label>
                  <Select id={fieldId('network')} {...form.register('network')}>
                    {storedOption('network', ['tcp', 'ws'])}
                    <option value="tcp">TCP</option>
                    <option value="ws">WebSocket</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('tlsMode')}>{t('nodeForm.k060')}</Label>
                  <Select
                    id={fieldId('tlsMode')}
                    value={String(tlsMode)}
                    onChange={(e) => form.setValue('tlsMode', Number(e.target.value))}
                  >
                    {storedOption('tlsMode', ['0', '1'])}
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
                  <Label htmlFor={fieldId('tlsMode')}>{t('nodeForm.k060')}</Label>
                  <Select
                    id={fieldId('tlsMode')}
                    value={String(tlsMode)}
                    onChange={(e) => form.setValue('tlsMode', Number(e.target.value))}
                  >
                    {storedOption('tlsMode', ['0', '1'])}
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
                  <Label htmlFor={fieldId('mieruTransport')}>{t('nodeForm.k188')}</Label>
                  <Select id={fieldId('mieruTransport')} {...form.register('mieruTransport')}>
                    {!['TCP', 'UDP'].includes(mieruTransport.trim().toUpperCase()) && (
                      <option value={mieruTransport}>
                        {t('nodeForm.k238', { v0: mieruTransport })}
                      </option>
                    )}
                    <option value="TCP">TCP</option>
                    <option value="UDP">UDP</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('mieruTrafficPattern')}>{t('nodeForm.k179')}</Label>
                  <Input placeholder="80,443" id={fieldId('mieruTrafficPattern')} {...form.register('mieruTrafficPattern')} />
                  <p className="text-[11px] text-secondary">{t('nodeForm.k180')}</p>
                </div>
              </div>
            )}

            {/* 9. Standard TLS + Optional ECH Generator */}
            {supportsStandardTls && (
              <div className="space-y-4 rounded-xl border border-border bg-subtle/25 p-4">
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label htmlFor={fieldId('tlsServerName')}>TLS SNI (server_name)</Label>
                    <Input placeholder="node.example.com" id={fieldId('tlsServerName')} {...form.register('tlsServerName')} />
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor={fieldId('tlsAlpnText')}>{t('nodeForm.k088')}</Label>
                    <Input placeholder="h2,http/1.1" id={fieldId('tlsAlpnText')} {...form.register('tlsAlpnText')} />
                  </div>
                </div>

                <div className="flex flex-wrap items-center justify-between gap-4">
                  <label className="inline-flex items-center gap-2 text-xs text-foreground cursor-pointer">
                    <Switch
                      checked={tlsAllowInsecure}
                      onCheckedChange={(v) => form.setValue('tlsAllowInsecure', v)}
                    />
                    <span>{t('nodeForm.k089')}</span>
                  </label>

                  {serverType !== 'tuic' && serverType !== 'anytls' && (
                    <div className="flex items-center gap-2">
                      <Switch
                        checked={echEnabled}
                        aria-label={t('nodeForm.k090')}
                        onCheckedChange={(v) => form.setValue('echEnabled', v)}
                      />
                      <span className="text-xs font-medium">{t('nodeForm.k090')}</span>
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={echMutation.isPending || saveMutation.isPending}
                        onClick={() => {
                          const domain = resolveEchPublicName();
                          if (!domain) {
                            toast.error(t('nodeForm.k123'));
                            return;
                          }
                          runDrawerWrite(() => echMutation.mutateAsync({ domain, forKey: drawerIdentity() }));
                        }}
                      >
                        <Sparkles className="h-3.5 w-3.5 text-brand" />
                        <span>{t('nodeForm.k091')}</span>
                      </Button>
                    </div>
                  )}
                </div>

                <div className="space-y-1.5">
                  <Label htmlFor={fieldId('echPublicName')}>{t('nodeForm.k121')}</Label>
                  <Input
                    className="font-mono text-xs"
                    placeholder="cdn.example.com"
                    id={fieldId('echPublicName')} {...form.register('echPublicName')}
                  />
                  <p className="text-[11px] text-secondary">{t('nodeForm.k122')}</p>
                </div>

                {echEnabled && (
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 pt-1">
                    <div className="space-y-1.5">
                      <Label htmlFor={fieldId('echConfig')}>ECH Configs (PEM)</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        id={fieldId('echConfig')} {...form.register('echConfig')}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={fieldId('echKey')}>ECH Private Key (PEM)</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        id={fieldId('echKey')} {...form.register('echKey')}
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
                <Label htmlFor={fieldId('finalmaskText')}>{t('nodeForm.k092')}</Label>
                <Textarea
                  rows={3}
                  className="font-mono text-xs"
                  placeholder='{"tcp":[{"type":"fragment","settings":{"packets":"tlshello","length":"10-20","interval":"10-20"}}]}'
                  // Round-22 C22-P2-1
                  // (`round22_nodeform_preserve_top`): for a
                  // stored type outside the supported list
                  // (naive / unknown) protocol_settings is
                  // preserved verbatim and finalmask edits
                  // would silently not save -- read-only with
                  // an explicit note instead of fake editing.
                  readOnly={
                    !SUPPORTED_NODE_PROTOCOLS.some((p) => p.value === serverType)
                  }
                  id={fieldId('finalmaskText')} {...form.register('finalmaskText')}
                />
                {!SUPPORTED_NODE_PROTOCOLS.some((p) => p.value === serverType) && (
                  <p className="text-[11px] text-secondary">{t('nodeForm.k240')}</p>
                )}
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
                  checked={showNode}
                  onCheckedChange={(v) => form.setValue('show', v)}
                />
                <span>{t('nodeForm.k095')}</span>
              </label>

              <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                <Switch
                  checked={enabledNode}
                  onCheckedChange={(v) => form.setValue('enabled', v)}
                />
                <span>{t('nodeForm.k096')}</span>
              </label>
            </div>

            {Object.keys(form.formState.errors).length > 0 && (
              <div role="alert" className="rounded-xl border border-danger/40 bg-danger/10 p-3 text-sm font-medium text-danger">
                {Object.entries(form.formState.errors)
                  .map(([field, err]) => `${field}: ${String((err as { message?: unknown })?.message ?? '')}`)
                  .join('；')}
              </div>
            )}
            <div className="flex items-center gap-2">
              <Button type="button" variant="outline" disabled={saveMutation.isPending || generationPending} onClick={() => { if (!writing.current && !actionMutex?.pendingRef.current && !saveMutation.isPending && !generationPending) onOpenChange(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={saveMutation.isPending || generationPending}>
                {saveMutation.isPending ? t('nodeForm.k097') : t('nodeForm.k098')}
              </Button>
            </div>
          </div>
          </fieldset>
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
                    <Label htmlFor={fieldId('certMode')}>{t('nodeForm.k137')}</Label>
                    <Select id={fieldId('certMode')} {...form.register('certMode')}>
                      {!['none', 'http', 'dns', 'self', 'file', 'content'].includes(
                        certMode,
                      ) && (
                        <option value={certMode}>
                          {t('nodeForm.k238', { v0: certMode })}
                        </option>
                      )}
                      <option value="none">{t('nodeForm.k138')}</option>
                      <option value="http">{t('nodeForm.k140')}</option>
                      <option value="dns">{t('nodeForm.k141')}</option>
                      <option value="self">{t('nodeForm.k139')}</option>
                      <option value="file">{t('nodeForm.k194')}</option>
                      <option value="content">{t('nodeForm.k142')}</option>
                    </Select>
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor={fieldId('certDomain')}>{t('nodeForm.k143')}</Label>
                    <Input placeholder="node.example.com" id={fieldId('certDomain')} {...form.register('certDomain')} />
                  </div>
                  {(certMode === 'http' || certMode === 'dns') && (
                    <>
                      <div className="space-y-1.5">
                        <Label htmlFor={fieldId('certEmail')}>{t('nodeForm.k144')}</Label>
                        <Input placeholder="admin@example.com" id={fieldId('certEmail')} {...form.register('certEmail')} />
                      </div>
                      {certMode === 'http' && (
                        <div className="space-y-1.5">
                          <Label htmlFor={fieldId('certHttpPort')}>{t('nodeForm.k145')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            id={fieldId('certHttpPort')} {...form.register('certHttpPort')}
                          />
                        </div>
                      )}
                    </>
                  )}
                  {certMode === 'dns' && (
                    <>
                      <div className="space-y-1.5">
                        <Label htmlFor={fieldId('certDnsProvider')}>{t('nodeForm.k146')}</Label>
                        <Select id={fieldId('certDnsProvider')} {...form.register('certDnsProvider')}>
                          {/* Round-20 C20-P2-1: unknown stored
                              provider shown verbatim, never
                              silently rewritten. */}
                          {!(DNS_PROVIDERS as readonly string[]).includes(
                            certDnsProvider,
                          ) &&
                            certDnsProvider && (
                              <option value={certDnsProvider}>
                                {t('nodeForm.k238', { v0: certDnsProvider })}
                              </option>
                            )}
                          {DNS_PROVIDERS.map((p) => (
                            <option key={p} value={p}>
                              {p}
                            </option>
                          ))}
                        </Select>
                      </div>
                      <div className="space-y-1.5">
                        <div className="flex items-center justify-between">
                          <Label htmlFor={fieldId('certDnsEnv')}>{t('nodeForm.k147')}</Label>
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
                          id={fieldId('certDnsEnv')} {...form.register('certDnsEnv', {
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
                        <Label htmlFor={fieldId('certFilePath')}>{t('nodeForm.k195')}</Label>
                        <Input
                          placeholder="/etc/ssl/certs/node.crt"
                          className="font-mono text-xs"
                          id={fieldId('certFilePath')} {...form.register('certFilePath')}
                        />
                      </div>
                      <div className="space-y-1.5">
                        <Label htmlFor={fieldId('certKeyPath')}>{t('nodeForm.k196')}</Label>
                        <Input
                          placeholder="/etc/ssl/private/node.key"
                          className="font-mono text-xs"
                          id={fieldId('certKeyPath')} {...form.register('certKeyPath')}
                        />
                      </div>
                    </>
                  )}
                </div>
                {certMode === 'content' ? (
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    <div className="space-y-1.5">
                      <Label htmlFor={fieldId('certContent')}>{t('nodeForm.k149')}</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        placeholder="-----BEGIN CERTIFICATE-----"
                        id={fieldId('certContent')} {...form.register('certContent')}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={fieldId('certKeyContent')}>{t('nodeForm.k150')}</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        placeholder="-----BEGIN PRIVATE KEY-----"
                        id={fieldId('certKeyContent')} {...form.register('certKeyContent')}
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
                        <p className="text-xs text-secondary">{serverType === 'anytls' ? t('nodeForm.k226') : t('nodeForm.k156')}</p>
                        {visionFlow ? (
                          <p className="text-xs text-secondary">{t('nodeForm.k228')}</p>
                        ) : null}
                      </div>
                      <Switch
                        checked={muxEnabled}
                        aria-label={t('nodeForm.k133')}
                        disabled={visionFlow && !muxEnabled}
                        onCheckedChange={(v) => form.setValue('muxEnabled', v)}
                      />
                    </div>
                    {muxUnknownKeys.length > 0 ? (
                      <div className="flex items-center justify-between gap-3">
                        <p className="text-xs text-danger">
                          {t('nodeForm.k244', { v0: muxUnknownKeys.join(', ') })}
                        </p>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          onClick={() => form.setValue('muxDropUnknownKeys', true)}
                        >
                          {t('nodeForm.k245')}
                        </Button>
                      </div>
                    ) : null}
                    {muxEnabled ? (
                      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                        {serverType !== 'anytls' ? (
                        <>
                        <div className="space-y-1.5">
                          <Label htmlFor={fieldId('muxProtocol')}>{t('nodeForm.k157')}</Label>
                          <Select id={fieldId('muxProtocol')} {...form.register('muxProtocol')}>
                      {storedOption('muxProtocol', ['yamux', 'smux', 'h2mux'])}
                            <option value="yamux">yamux</option>
                            <option value="smux">smux</option>
                            <option value="h2mux">h2mux</option>
                          </Select>
                        </div>
                        <div className="space-y-1.5">
                          <Label htmlFor={fieldId('muxMaxConnections')}>{t('nodeForm.k158')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            disabled={muxStreamsSet}
                            id={fieldId('muxMaxConnections')} {...form.register('muxMaxConnections')}
                          />
                          {muxStreamsSet && muxMaxConnections > 0 ? (
                            <p className="text-xs text-secondary">{t('nodeForm.k229')}</p>
                          ) : null}
                        </div>
                        <div className="space-y-1.5">
                          <Label htmlFor={fieldId('muxMinStreams')}>{t('nodeForm.k186')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            id={fieldId('muxMinStreams')} {...form.register('muxMinStreams')}
                          />
                        </div>
                        </>
                        ) : null}
                        <div className="space-y-1.5">
                          <Label htmlFor={fieldId('muxMaxStreams')}>{t('nodeForm.k187')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            max={serverType === 'anytls' ? 1024 : undefined}
                            id={fieldId('muxMaxStreams')} {...form.register('muxMaxStreams')}
                          />
                          {form.formState.errors.muxMaxStreams ? (
                            <p className="text-xs text-danger">{t('nodeForm.k230')}</p>
                          ) : null}
                          {form.formState.errors.muxMinStreams ? (
                            <p className="text-xs text-danger">{t('nodeForm.k231')}</p>
                          ) : null}
                        </div>
                        {serverType !== 'anytls' ? (
                        <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                          <Switch
                            checked={muxPadding}
                            onCheckedChange={(v) => form.setValue('muxPadding', v)}
                          />
                          <span>{t('nodeForm.k159')}</span>
                        </label>
                        ) : null}
                      </div>
                    ) : null}
                  </>
                ) : (
                  <p className="text-sm text-secondary">{t('nodeForm.k164')}</p>
                )}
              </TabsContent>

              <TabsContent value="outbounds" className="space-y-1.5">
                <Label htmlFor={fieldId('customOutboundsText')}>{t('nodeForm.k093')}</Label>
                <Textarea
                  rows={10}
                  className="font-mono text-xs"
                  placeholder='[{"tag":"direct","protocol":"freedom"}]'
                  id={fieldId('customOutboundsText')} {...form.register('customOutboundsText')}
                />
                <p className="text-[11px] text-secondary">{t('nodeForm.k189')}</p>
              </TabsContent>

              <TabsContent value="routes" className="space-y-1.5">
                <Label htmlFor={fieldId('customRoutesText')}>{t('nodeForm.k094')}</Label>
                <Textarea
                  rows={10}
                  className="font-mono text-xs"
                  placeholder='[{"type":"field","domain":["geosite:cn"],"outboundTag":"direct"}]'
                  id={fieldId('customRoutesText')} {...form.register('customRoutesText')}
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
                  runDrawerWrite(() => vlessencMutation.mutateAsync({ auth: vlessencPendingAuth, forKey: drawerIdentity() }));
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
