import { pollingInterval } from '@/lib/polling';
import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useNavigate } from '@tanstack/react-router';
import {
  Activity,
  Check,
  Copy,
  Cpu,
  Edit3,
  Eye,
  HardDrive,
  KeyRound,
  MemoryStick,
  Plus,
  RefreshCw,
  Search,
  Server,
  Terminal,
  Trash2,
  X,
} from 'lucide-react';
import { useEffect, useMemo, useState, useRef } from 'react';
import { useForm } from 'react-hook-form';
import {
  Area,
  AreaChart,
  CartesianGrid,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts';
import { z } from 'zod';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { Switch } from '@/components/ui/controls';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { copyTextToClipboard } from '@/lib/clipboard';
import { formatBytes, formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPending, useMutexPendingList, type ActionMutex } from '@/lib/use-action-mutex';

// ---------------------------------------------------------------------------
// Original xboard-admin-dist machine page, ported 1:1 in layout and copy.
// Status derivation, relative time, and load thresholds follow the original:
//   status: !is_active -> inactive; !last_seen_at -> never;
//           now - last_seen_at < 300s -> online; else offline.
//   relative time: <60s "Ns", <60m "Nm", <24h "Nh", else "Nd".
//   high load: cpu >= 85, mem >= 90, disk >= 90 (warn: 70 / 75 / 80).
// ---------------------------------------------------------------------------

const ONLINE_WINDOW_SECS = 300;

type MachineStatus = 'inactive' | 'never' | 'online' | 'offline';

export function machineStatusOf(m: Schemas['ServerMachineDto']): MachineStatus {
  if (!m.is_active) return 'inactive';
  if (m.last_seen_at == null) return 'never';
  const seen = typeof m.last_seen_at === 'number' ? m.last_seen_at : Date.parse(m.last_seen_at) / 1000;
  if (!Number.isFinite(seen)) return 'never';
  return Date.now() / 1000 - seen < ONLINE_WINDOW_SECS ? 'online' : 'offline';
}

/** Relative time exactly like the original (`h5t`): 45s / 12m / 3h / 2d, "-" when never. */
export function relativeTime(unixOrIso: number | string | null | undefined): string {
  if (unixOrIso == null) return '-';
  const secs =
    typeof unixOrIso === 'number' ? unixOrIso : Math.floor(Date.parse(unixOrIso) / 1000);
  if (!Number.isFinite(secs)) return '-';
  const diff = Math.floor(Date.now() / 1000 - secs);
  if (diff < 60) return `${Math.max(0, diff)}s`;
  if (diff < 3600) return `${Math.floor(diff / 60)}m`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h`;
  return `${Math.floor(diff / 86400)}d`;
}

interface MachineLoad {
  cpu: number;
  memTotal: number;
  memUsed: number;
  diskTotal: number;
  diskUsed: number;
  netIn: number | null;
  netOut: number | null;
  updatedAt: number | string | null;
}

function parseLoad(raw: unknown): MachineLoad | null {
  if (!raw || typeof raw !== 'object') return null;
  const o = raw as Record<string, unknown>;
  const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : 0);
  const mem = (o.mem ?? {}) as Record<string, unknown>;
  const disk = (o.disk ?? {}) as Record<string, unknown>;
  const net = (o.net ?? null) as Record<string, unknown> | null;
  return {
    cpu: num(o.cpu),
    memTotal: num(mem.total),
    memUsed: num(mem.used),
    diskTotal: num(disk.total),
    diskUsed: num(disk.used),
    netIn: net && typeof net.in_speed === 'number' ? net.in_speed : null,
    netOut: net && typeof net.out_speed === 'number' ? net.out_speed : null,
    updatedAt: (o.updated_at as number | string | null) ?? null,
  };
}

function loadPercents(load: MachineLoad) {
  // R3 C-L3: clamp display percents; raw values can exceed 100
  // or go negative on malformed load reports.
  const clamp = (v: number) => Math.min(100, Math.max(0, Number.isFinite(v) ? v : 0));
  return {
    cpu: clamp(load.cpu),
    mem: clamp(load.memTotal > 0 ? (load.memUsed / load.memTotal) * 100 : 0),
    disk: clamp(load.diskTotal > 0 ? (load.diskUsed / load.diskTotal) * 100 : 0),
  };
}

const LOAD_THRESHOLDS = {
  cpu: { warn: 70, danger: 85 },
  mem: { warn: 75, danger: 90 },
  disk: { warn: 80, danger: 90 },
} as const;

type LoadTone = 'ok' | 'warn' | 'danger';

function toneFor(value: number, kind: keyof typeof LOAD_THRESHOLDS): LoadTone {
  const th = LOAD_THRESHOLDS[kind];
  if (value >= th.danger) return 'danger';
  if (value >= th.warn) return 'warn';
  return 'ok';
}

function isHighLoad(m: Schemas['ServerMachineDto']): boolean {
  const load = parseLoad(m.load_status);
  if (!load) return false;
  const p = loadPercents(load);
  return (
    p.cpu >= LOAD_THRESHOLDS.cpu.danger ||
    p.mem >= LOAD_THRESHOLDS.mem.danger ||
    p.disk >= LOAD_THRESHOLDS.disk.danger
  );
}

function toneBarClass(tone: LoadTone): string {
  return tone === 'danger' ? 'bg-danger' : tone === 'warn' ? 'bg-warning' : 'bg-brand';
}

function statusBadgeClass(status: MachineStatus): string {
  switch (status) {
    case 'online':
      return 'border-0 bg-success/10 text-success';
    case 'offline':
      return 'bg-danger/10 text-danger';
    case 'never':
      return 'border border-border text-muted';
    case 'inactive':
      return 'bg-subtle text-muted';
  }
}

function statusLabel(status: MachineStatus): string {
  switch (status) {
    case 'online':
      return t('nodeMachines.k051');
    case 'offline':
      return t('nodeMachines.k052');
    case 'never':
      return t('nodeMachines.k070');
    case 'inactive':
      return t('nodeMachines.k114');
  }
}

function StatusBadge({ machine }: { machine: Schemas['ServerMachineDto'] }) {
  const status = machineStatusOf(machine);
  return (
    <span
      className={cn(
        'inline-flex min-h-8 items-center rounded-full px-3 py-1 text-[13px] font-bold',
        statusBadgeClass(status),
      )}
    >
      {statusLabel(status)}
    </span>
  );
}

function StatusDot({ status }: { status: MachineStatus }) {
  return (
    <span
      className={cn(
        'size-3 shrink-0 rounded-full ring-4 ring-subtle',
        status === 'online'
          ? 'bg-success'
          : status === 'offline'
            ? 'bg-danger'
            : 'bg-muted',
      )}
    />
  );
}

/** Thin labeled progress bar used by the load cell and the load card. */
function LoadBar({
  label,
  value,
  kind,
  icon,
}: {
  label: string;
  value: number;
  kind: keyof typeof LOAD_THRESHOLDS;
  icon: React.ReactNode;
}) {
  const tone = toneFor(value, kind);
  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between gap-2">
        <span className="flex items-center gap-1.5 text-xs font-bold tracking-wide text-secondary">
          {icon}
          {label}
        </span>
        <span className="font-mono text-sm font-semibold text-foreground tabular-nums">
          {value.toFixed(0)}%
        </span>
      </div>
      <div className="h-2 overflow-hidden rounded-full bg-subtle">
        <div
          className={cn('h-full rounded-full transition-all', toneBarClass(tone))}
          style={{ width: `${Math.min(100, Math.max(0, value))}%` }}
        />
      </div>
    </div>
  );
}

/** Fleet board: ink panel carrying the same derived fleet stats —
 * total / online / offline / high load / hosted nodes — as one
 * ledger figure with a proportion bar, not five equal chips. */
function OverviewStrip({ machines }: { machines: Schemas['ServerMachineDto'][] }) {
  const total = machines.length;
  const online = machines.filter((m) => machineStatusOf(m) === 'online').length;
  const offline = machines.filter((m) => {
    const status = machineStatusOf(m);
    return status === 'offline' || status === 'never';
  }).length;
  const highLoad = machines.filter(isHighLoad).length;
  const hosted = machines.reduce((sum, m) => sum + (m.servers_count ?? 0), 0);
  const cells = [
    { key: 'offline', label: t('nodeMachines.k065'), hint: t('nodeMachines.k066'), value: offline },
    { key: 'highLoad', label: t('nodeMachines.k058'), hint: undefined, value: highLoad },
    { key: 'hosted', label: t('nodeMachines.k067'), hint: t('nodeMachines.k062', { v0: hosted }), value: hosted },
  ];
  return (
    <section className="xb-soft-panel overflow-hidden rounded-[1.25rem]">
      <div className="grid gap-6 p-5 sm:p-8 lg:grid-cols-[minmax(0,1fr)_auto] lg:items-end">
        <div className="min-w-0">
          <div className="mb-5 h-1 w-12 rounded-full bg-brand" aria-hidden="true" />
          <p className="text-sm font-semibold opacity-70">{t('nodeMachines.k063')}</p>
          <div className="mt-2 flex flex-wrap items-baseline gap-x-4 gap-y-1">
            <span className="font-display text-[3rem] leading-none sm:text-[3.5rem] font-[750] tracking-[-0.03em] tabular-nums">
              {online}
              <span className="opacity-45"> / {total}</span>
            </span>
            <span className="text-base font-semibold opacity-80">{t('nodeMachines.k064')}</span>
          </div>
          <div className="mt-6 flex h-2.5 overflow-hidden rounded-full bg-white/12" aria-hidden="true">
            {total > 0 && (
              <>
                <span
                  className="h-full bg-success-bright"
                  style={{ width: `${(online / total) * 100}%` }}
                />
                <span
                  className="h-full bg-danger-bright"
                  style={{ width: `${(offline / total) * 100}%` }}
                />
              </>
            )}
          </div>
          <p className="mt-5 text-sm font-medium opacity-70 tabular-nums">
            {t('nodeMachines.k061')} {total} · {t('nodeMachines.k062', { v0: hosted })}
          </p>
        </div>
        <dl className="grid grid-cols-3 gap-x-10 gap-y-6">
          {cells.map((cell) => (
            <div key={cell.key}>
              <dt className="text-sm font-semibold opacity-70">{cell.label}</dt>
              <dd
                className={
                  cell.key === 'offline' && cell.value > 0
                    ? 'mt-1.5 font-display text-4xl font-[750] tracking-[-0.02em] text-danger-bright tabular-nums'
                    : cell.key === 'highLoad' && cell.value > 0
                      ? 'mt-1.5 font-display text-4xl font-[750] tracking-[-0.02em] text-warning-bright tabular-nums'
                      : 'mt-1.5 font-display text-4xl font-[750] tracking-[-0.02em] tabular-nums'
                }
              >
                {cell.value}
              </dd>
              {cell.hint ? (
                <p className="mt-1 max-w-36 text-[13px] leading-snug font-medium opacity-60">
                  {cell.hint}
                </p>
              ) : null}
            </div>
          ))}
        </dl>
      </div>
    </section>
  );
}

const machineSchema = z.object({
  name: z.string().trim().min(1, t('nodeMachines.k001')),
  notes: z.string(),
  isActive: z.boolean(),
});

type MachineFormValues = z.infer<typeof machineSchema>;

const HISTORY_RANGES = [
  { label: '1h', hours: 1, limit: 60 },
  { label: '6h', hours: 6, limit: 180 },
  { label: '12h', hours: 12, limit: 360 },
  { label: '24h', hours: 24, limit: 360 },
] as const;

function formatSpeed(bytesPerSec: number | null | undefined): string {
  if (bytesPerSec == null || bytesPerSec < 0) return '-';
  return `${formatBytes(bytesPerSec)}/s`;
}

function formatChartTime(recordedAt: string | number | null, short: boolean): string {
  if (recordedAt == null) return '';
  const raw = new Date(typeof recordedAt === 'number' ? recordedAt * 1000 : recordedAt);
  if (Number.isNaN(raw.getTime())) return '';
  // Beijing time (UTC+8) regardless of browser timezone.
  const d = new Date(raw.getTime() + 8 * 3600 * 1000);
  const hh = String(d.getUTCHours()).padStart(2, '0');
  const mm = String(d.getUTCMinutes()).padStart(2, '0');
  if (short) return `${hh}:${mm}`;
  return `${String(d.getUTCMonth() + 1).padStart(2, '0')}/${String(d.getUTCDate()).padStart(2, '0')} ${hh}:${mm}`;
}

/** Token card (original `I3t`): show/hide with a 180s auto-hide countdown. */
function TokenCard({
  machineId,
  onReset,
  resetPending,
}: {
  machineId: number;
  onReset: () => void;
  resetPending: boolean;
}) {
  const toast = useToast();
  const [visible, setVisible] = useState(false);
  const [token, setToken] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [copied, setCopied] = useState(false);
  const [secondsLeft, setSecondsLeft] = useState(0);
  const [confirmReset, setConfirmReset] = useState(false);
  // Round-9 C9-P2-3: a reset invalidates any in-flight getToken.
  const tokenGenRef = useRef(0);

  // Round-10 C10-P2-1: while a reset is in flight the old token
  // must not be (re)shown; hide + invalidate any in-flight fetch.
  useEffect(() => {
    if (resetPending) {
      tokenGenRef.current += 1;
      setVisible(false);
      setToken(null);
    }
  }, [resetPending]);

  useEffect(() => {
    if (!visible) return;
    setSecondsLeft(180);
    const timer = window.setInterval(() => {
      setSecondsLeft((s) => {
        if (s <= 1) {
          window.clearInterval(timer);
          setVisible(false);
          setToken(null);
          return 0;
        }
        return s - 1;
      });
    }, 1000);
    return () => window.clearInterval(timer);
  }, [visible]);

  const show = async () => {
    if (resetPending) return;
    if (visible) {
      setVisible(false);
      setToken(null);
      return;
    }
    setLoading(true);
    const gen = tokenGenRef.current;
    try {
      const res = await unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/machine/getToken', {
          params: { path: adminPathParams(), query: { id: machineId } },
        }),
      );
      if (gen !== tokenGenRef.current) return;
      setToken(res.token);
      setVisible(true);
    } catch {
      toast.error(t('nodeMachines.k099'));
    } finally {
      setLoading(false);
    }
  };

  const copy = async () => {
    if (!token) return;
    try {
      if (!(await copyTextToClipboard(token))) throw new Error('copy failed');
      setCopied(true);
      window.setTimeout(() => setCopied(false), 2000);
      toast.success(t('nodeMachines.k085'));
    } catch {
      toast.error(t('nodeMachines.k006'));
    }
  };

  const mm = Math.floor(secondsLeft / 60);
  const ss = String(secondsLeft % 60).padStart(2, '0');
  return (
    <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
      <div className="flex items-center justify-between border-b border-border px-6 py-4">
        <h3 className="flex items-center gap-2.5 text-base font-bold text-foreground">
          <KeyRound className="size-4 text-muted" />
          {t('nodeMachines.k078')}
        </h3>
        {visible && secondsLeft > 0 && (
          <span
            role="timer"
            className={cn(
              'font-mono text-xs tabular-nums',
              secondsLeft <= 30 ? 'animate-pulse text-danger' : 'text-muted',
            )}
          >
            {t('nodeMachines.k086', { v0: `${mm}:${ss}` })}
          </span>
        )}
      </div>
      <div className="space-y-3 px-4 py-3">
        <p className="text-xs text-muted">{t('nodeMachines.k079')}</p>
        {visible && token ? (
          <div className="flex items-center gap-2 rounded-lg border border-border bg-subtle/50 p-3">
            <code className="flex-1 break-all font-mono text-xs text-foreground">{token}</code>
            <Button type="button" variant="ghost" size="icon" className="h-7 w-7 shrink-0" onClick={copy} aria-label={t('nodeMachines.k085')}>
              {copied ? <Check className="h-3.5 w-3.5 text-success" /> : <Copy className="h-3.5 w-3.5" />}
            </Button>
          </div>
        ) : null}
        <div className="flex gap-2">
          <Button type="button" variant="outline" size="sm" className="h-11 font-mono text-sm" onClick={show} disabled={loading || resetPending}>
            {loading ? (
              <RefreshCw className="mr-1.5 h-3.5 w-3.5 animate-spin" />
            ) : visible ? (
              <Eye className="mr-1.5 h-3.5 w-3.5" />
            ) : (
              <Eye className="mr-1.5 h-3.5 w-3.5" />
            )}
            {visible ? t('nodeMachines.k081') : t('nodeMachines.k080')}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-11 font-mono text-sm"
            disabled={resetPending || loading}
            onClick={() => setConfirmReset(true)}
          >
            <RefreshCw className="mr-1.5 h-3.5 w-3.5" />
            {t('nodeMachines.k082')}
          </Button>
        </div>
      </div>
      <Dialog open={confirmReset} onOpenChange={setConfirmReset}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t('nodeMachines.k083')}</DialogTitle>
            <DialogDescription>{t('nodeMachines.k084')}</DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => setConfirmReset(false)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={resetPending}
              onClick={() => {
                tokenGenRef.current += 1;
                setConfirmReset(false);
                setVisible(false);
                setToken(null);
                onReset();
              }}
            >
              {t('nodeMachines.k082')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </section>
  );
}

/** Install card (original `R3t`): one-click command with hover-reveal copy. */
function InstallCard({ machineId, resetPending }: { machineId: number; resetPending: boolean }) {
  const toast = useToast();
  const [copied, setCopied] = useState(false);
  // R3 C-L3: the install command embeds the machine token —
  // masked until explicitly revealed, auto-hide after 180s,
  // same bar as the token card.
  const [revealed, setRevealed] = useState(false);
  const revealTimerRef = useRef<number | null>(null);
  useEffect(() => () => {
    if (revealTimerRef.current !== null) window.clearTimeout(revealTimerRef.current);
  }, []);
  // Round-10 C10-P2-1: a token reset hides the install command;
  // the refetched (new-token) command must not auto-reveal.
  useEffect(() => {
    if (resetPending) setRevealed(false);
  }, [resetPending]);
  const installQuery = useQuery({
    queryKey: ['admin', 'machine-install', machineId],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/machine/installCommand', {
          params: { path: adminPathParams(), query: { id: machineId } },
        }),
      ),
  });
  const command = installQuery.data?.command ?? '';
  const copy = async () => {
    // Round-11 C11-P2-3: copy is masked like display during reset.
    if (!command || resetPending || installQuery.isFetching) return;
    try {
      if (!(await copyTextToClipboard(command))) throw new Error('copy failed');
      setCopied(true);
      window.setTimeout(() => setCopied(false), 2000);
      toast.success(t('nodeMachines.k091'));
    } catch {
      toast.error(t('nodeMachines.k006'));
    }
  };
  return (
    <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
      <div className="border-b border-border px-6 py-4">
        <h3 className="flex items-center gap-2.5 text-base font-bold text-foreground">
          <Terminal className="size-4 text-muted" />
          {t('nodeMachines.k088')}
        </h3>
      </div>
      <div className="space-y-3 px-4 py-3">
        <p className="text-xs text-muted">{t('nodeMachines.k089')}</p>
        <div className="group relative rounded-lg border border-border bg-subtle/50 p-3">
          <code className="block whitespace-pre-wrap break-all pr-8 font-mono text-xs text-foreground">
            {installQuery.isLoading
              ? t('nodeMachines.k093')
              : !command
                ? t('nodeMachines.k069')
                : revealed && !installQuery.isFetching && !resetPending
                  ? command
                  : '••••••••••••••••••••••••••••••••'}
          </code>
          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="absolute right-2 top-2 h-7 w-7 opacity-0 transition-opacity group-hover:opacity-100"
            onClick={copy}
            disabled={installQuery.isFetching || resetPending || !command}
            aria-label={t('nodeMachines.k090')}
          >
            {copied ? <Check className="h-3.5 w-3.5 text-success" /> : <Copy className="h-3.5 w-3.5" />}
          </Button>
        </div>
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="text-xs text-muted">{t('nodeMachines.k092')}</p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="gap-1.5 font-mono text-xs"
            onClick={copy}
            disabled={installQuery.isFetching || resetPending || !command}
          >
            {copied ? <Check className="h-3.5 w-3.5 text-success" /> : <Copy className="h-3.5 w-3.5" />}
            {copied ? t('nodeMachines.k005') : t('nodeMachines.k090')}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="gap-1.5 font-mono text-xs"
            disabled={!command || resetPending || installQuery.isFetching}
            onClick={() => {
              if (revealTimerRef.current !== null) {
                window.clearTimeout(revealTimerRef.current);
                revealTimerRef.current = null;
              }
              setRevealed((v) => !v);
              if (!revealed) {
                revealTimerRef.current = window.setTimeout(() => setRevealed(false), 180_000);
              }
            }}
          >
            <Eye className="h-3.5 w-3.5" />
            {revealed ? t('settings.k099') : t('settings.k098')}
          </Button>
        </div>
      </div>
    </section>
  );
}

/** Load card (original `L3t`): CPU / memory / disk bars + network speeds. */
function LoadCard({ machine }: { machine: Schemas['ServerMachineDto'] }) {
  const load = parseLoad(machine.load_status);
  const p = load ? loadPercents(load) : null;
  return (
    <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
      <div className="border-b border-border px-6 py-4">
        <h3 className="flex items-center gap-2.5 text-base font-bold text-foreground">
          <Activity className="size-4 text-muted" />
          {t('nodeMachines.k068')}
        </h3>
      </div>
      <div className="px-4 py-3">
        {!load || !p ? (
          <p className="text-xs text-muted">{t('nodeMachines.k069')}</p>
        ) : (
          <div className="space-y-3">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between text-xs">
                <span className="flex items-center gap-1.5 text-muted">
                  <Cpu className="h-3.5 w-3.5" /> {t('nodeMachines.k115')}
                </span>
                <span className="font-mono font-medium text-foreground">{load.cpu.toFixed(1)}%</span>
              </div>
              <div className="h-2 overflow-hidden rounded-full bg-subtle">
                <div className={cn('h-full rounded-full', toneBarClass(toneFor(p.cpu, 'cpu')))} style={{ width: `${Math.min(100, p.cpu)}%` }} />
              </div>
            </div>
            <div className="space-y-1.5">
              <div className="flex items-center justify-between text-xs">
                <span className="flex items-center gap-1.5 text-muted">
                  <MemoryStick className="h-3.5 w-3.5" /> {t('nodeMachines.k102')}
                </span>
                <span className="font-mono font-medium text-foreground">
                  {formatBytes(load.memUsed)} / {formatBytes(load.memTotal)}
                </span>
              </div>
              <div className="h-2 overflow-hidden rounded-full bg-subtle">
                <div className={cn('h-full rounded-full', toneBarClass(toneFor(p.mem, 'mem')))} style={{ width: `${Math.min(100, p.mem)}%` }} />
              </div>
            </div>
            <div className="space-y-1.5">
              <div className="flex items-center justify-between text-xs">
                <span className="flex items-center gap-1.5 text-muted">
                  <HardDrive className="h-3.5 w-3.5" /> {t('nodeMachines.k101')}
                </span>
                <span className="font-mono font-medium text-foreground">
                  {formatBytes(load.diskUsed)} / {formatBytes(load.diskTotal)}
                </span>
              </div>
              <div className="h-2 overflow-hidden rounded-full bg-subtle">
                <div className={cn('h-full rounded-full', toneBarClass(toneFor(p.disk, 'disk')))} style={{ width: `${Math.min(100, p.disk)}%` }} />
              </div>
            </div>
            {load.netIn != null && load.netOut != null ? (
              <div className="space-y-1.5">
                <div className="flex items-center justify-between text-xs">
                  <span className="flex items-center gap-1.5 text-muted">
                    <Activity className="h-3.5 w-3.5" /> {t('nodeMachines.k075')}
                  </span>
                  <span className="font-mono font-medium text-foreground">
                    ↓{formatSpeed(load.netIn)} ↑{formatSpeed(load.netOut)}
                  </span>
                </div>
              </div>
            ) : null}
          </div>
        )}
      </div>
    </section>
  );
}

/** Load trend chart (original `E3t`): CPU / MEM / DISK areas + NET in/out, range buttons. */
function HistoryChart({ machineId }: { machineId: number }) {
  const [range, setRange] = useState<(typeof HISTORY_RANGES)[number]>(HISTORY_RANGES[3]);
  const [hidden, setHidden] = useState<Set<string>>(new Set());
  const historyQuery = useQuery({
    queryKey: ['admin', 'machine-history', machineId, range.label],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/machine/history', {
          params: {
            path: adminPathParams(),
            query: { machine_id: machineId, range_hours: range.hours, limit: range.limit },
          },
        }),
      ),
    refetchInterval: pollingInterval(range.hours >= 12 ? 120_000 : 30_000),
  });
  const rows = historyQuery.data ?? [];
  const hasNet = rows.some((r) => r.net_in_speed != null);
  const data = useMemo(
    () =>
      rows.map((r) => ({
        time: formatChartTime(r.recorded_at, range.hours <= 6),
        cpu: Number(r.cpu.toFixed(1)),
        mem: r.mem_total > 0 ? Number(((r.mem_used / r.mem_total) * 100).toFixed(1)) : 0,
        disk: r.disk_total > 0 ? Number(((r.disk_used / r.disk_total) * 100).toFixed(1)) : 0,
        netIn: r.net_in_speed ?? null,
        netOut: r.net_out_speed ?? null,
      })),
    [rows, range.hours],
  );
  const series = [
    { key: 'cpu', label: 'CPU', color: 'var(--brand)', axis: 'pct' },
    { key: 'mem', label: 'MEM', color: 'var(--warning)', axis: 'pct' },
    { key: 'disk', label: 'DISK', color: 'var(--danger)', axis: 'pct' },
    ...(hasNet
      ? [
          { key: 'netIn', label: '↓ IN', color: 'var(--success)', axis: 'speed' },
          { key: 'netOut', label: '↑ OUT', color: 'var(--chart-3)', axis: 'speed' },
        ]
      : []),
  ] as const;
  const toggle = (key: string) =>
    setHidden((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  return (
    <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
      <div className="flex items-center justify-between border-b border-border px-6 py-4">
        <h3 className="flex items-center gap-2.5 text-base font-bold text-foreground">
          <Activity className="size-4 text-muted" />
          {t('nodeMachines.k074')}
        </h3>
        <div className="flex gap-1">
          {HISTORY_RANGES.map((r) => (
            <button
              key={r.label}
              type="button"
              onClick={() => setRange(r)}
              className={cn(
                'cursor-pointer rounded px-2 py-0.5 text-xs transition-colors',
                range.label === r.label
                  ? 'bg-brand text-brand-fg'
                  : 'text-muted hover:bg-subtle',
              )}
            >
              {r.label}
            </button>
          ))}
        </div>
      </div>
      <div className="px-4 py-3">
        {historyQuery.isLoading ? (
          <div className="h-56 w-full animate-pulse rounded-lg bg-subtle/50" />
        ) : data.length === 0 ? (
          <p className="py-10 text-center text-[15px] font-medium text-secondary">{t('nodeMachines.k076')}</p>
        ) : (
          <div className="space-y-2">
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-sm font-semibold">
              {series.map((s, i) => (
                <span key={s.key} className="contents">
                  {i === 3 && hasNet ? <span className="text-border">|</span> : null}
                  <button
                    type="button"
                    onClick={() => toggle(s.key)}
                    className={cn(
                      'inline-flex min-h-11 cursor-pointer items-center gap-2 rounded-full px-3 py-1.5 transition-opacity hover:bg-subtle',
                      hidden.has(s.key) ? 'opacity-30 line-through' : 'opacity-100',
                    )}
                  >
                    <span className="size-3 rounded-full" style={{ backgroundColor: s.color }} />
                    <span className="text-foreground">{s.label}</span>
                  </button>
                </span>
              ))}
            </div>
            <div className="h-56 w-full">
              <ResponsiveContainer width="100%" height="100%" minWidth={0}>
                <AreaChart data={data}>
                  <defs>
                    {series
                      .filter((s) => !hidden.has(s.key))
                      .map((s) => (
                        <linearGradient key={s.key} id={`${s.key}Fill`} x1="0" y1="0" x2="0" y2="1">
                          <stop offset="5%" stopColor={s.color} stopOpacity={0.25} />
                          <stop offset="95%" stopColor={s.color} stopOpacity={0} />
                        </linearGradient>
                      ))}
                  </defs>
                  <CartesianGrid vertical={false} strokeDasharray="3 3" stroke="var(--border)" />
                  <XAxis dataKey="time" tickLine={false} axisLine={false} fontSize={10} />
                  <YAxis
                    yAxisId="pct"
                    domain={[0, 100]}
                    tickLine={false}
                    axisLine={false}
                    fontSize={10}
                    unit="%"
                    width={36}
                  />
                  {hasNet ? (
                    <YAxis
                      yAxisId="speed"
                      orientation="right"
                      tickLine={false}
                      axisLine={false}
                      fontSize={10}
                      tickFormatter={(v: number) => formatBytes(v)}
                      width={56}
                    />
                  ) : null}
                  <Tooltip
                    contentStyle={{
                      backgroundColor: 'var(--surface)',
                      borderColor: 'var(--border)',
                      borderRadius: '0.5rem',
                      fontSize: '12px',
                    }}
                  />
                  {series
                    .filter((s) => !hidden.has(s.key))
                    .map((s) => (
                      <Area
                        key={s.key}
                        yAxisId={s.axis}
                        type="monotone"
                        dataKey={s.key}
                        stroke={s.color}
                        fill={`url(#${s.key}Fill)`}
                        strokeWidth={s.key === 'cpu' ? 2 : 1.5}
                        strokeOpacity={s.key === 'disk' ? 0.45 : 1}
                        fillOpacity={s.key === 'disk' ? 0.35 : 1}
                        connectNulls={false}
                      />
                    ))}
                </AreaChart>
              </ResponsiveContainer>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}

/** Associated nodes card (original `M3t`): table + enable toggle + unbind + bind dialog. */
function AssociatedNodesCard({
  machine,
  onBindOpen,
  onOpenNodeManage,
  mutex,
  actionPending,
}: {
  machine: Schemas['ServerMachineDto'];
  onBindOpen: () => void;
  onOpenNodeManage: () => void;
  mutex: ActionMutex;
  actionPending: boolean;
}) {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [busyIds, setBusyIds] = useState<Set<number>>(new Set());
  const nodesQuery = useQuery({
    queryKey: ['admin', 'machine-nodes', machine.id],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/machine/nodes', {
          params: { path: adminPathParams(), query: { machine_id: machine.id } },
        }),
      ),
  });
  const nodes = nodesQuery.data ?? [];
  const enabledCount = nodes.filter((n) => n.enabled).length;
  // C15-P2-1 (`round15_machines_mutex`): toggle/unbind join page group.
  useMutexPending(mutex, `machine-nodes:${machine.id}`, busyIds.size > 0);

  const updateNode = async (id: number, patch: Record<string, unknown>, onOk?: () => void) => {
    if (mutex.pendingRef.current) return;
    setBusyIds((prev) => new Set(prev).add(id));
    try {
      await unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/update', {
          params: { path: adminPathParams() },
          body: { id, ...patch },
        }),
      );
      await queryClient.invalidateQueries({ queryKey: ['admin', 'machine-nodes'] });
      await queryClient.invalidateQueries({ queryKey: ['admin', 'server-machines'] });
      onOk?.();
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeMachines.k105'));
    } finally {
      setBusyIds((prev) => {
        const next = new Set(prev);
        next.delete(id);
        return next;
      });
    }
  };

  return (
    <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
      <div className="flex items-center justify-between gap-3 border-b border-border px-4 py-3">
        <h3 className="text-sm font-semibold text-foreground">{t('nodeMachines.k033')}</h3>
        <div className="flex items-center gap-2">
          <span className="rounded bg-subtle px-2 py-0.5 text-xs font-medium text-secondary">
            {t('nodeMachines.k103', { v0: nodes.length })}
          </span>
          <span className="rounded border border-border px-2 py-0.5 text-xs font-medium text-secondary">
            {t('nodeMachines.k104', { v0: enabledCount })}
          </span>
          <Button type="button" variant="ghost" size="sm" className="h-11 gap-1.5 text-sm" disabled={actionPending} onClick={() => { if (!actionPending) onBindOpen(); }}>
            <Plus className="size-3.5" />
            {t('nodeMachines.k034')}
          </Button>
          <Button type="button" variant="ghost" size="sm" className="h-11 gap-1.5 text-sm" disabled={actionPending} onClick={() => { if (!actionPending) onOpenNodeManage(); }}>
            {t('nodeMachines.k049')}
            <Eye className="size-3.5" />
          </Button>
        </div>
      </div>
      <div className="px-4 py-3">
        {nodesQuery.isLoading ? (
          <div className="space-y-2">
            <div className="h-8 w-full animate-pulse rounded bg-subtle/50" />
            <div className="h-8 w-full animate-pulse rounded bg-subtle/50" />
            <div className="h-8 w-full animate-pulse rounded bg-subtle/50" />
          </div>
        ) : nodes.length > 0 ? (
          <div className="overflow-x-auto rounded-lg border border-border">
            <table className="w-full min-w-[480px] text-xs">
              <thead>
                <tr className="border-b border-border bg-subtle/30">
                  <th className="px-3 py-2 text-left font-mono font-medium text-secondary">{t('nodeMachines.k007')}</th>
                  <th className="px-3 py-2 text-left font-mono font-medium text-secondary">{t('nodes.k021')}</th>
                  <th className="px-3 py-2 text-left font-mono font-medium text-secondary">{t('nodes.k020')}</th>
                  <th className="px-3 py-2 text-center font-mono font-medium text-secondary">{t('nodeMachines.k116')}</th>
                  <th className="w-10 px-2 py-2" />
                </tr>
              </thead>
              <tbody>
                {nodes.map((n) => (
                  <tr key={n.id} className="border-b border-border last:border-0">
                    <td className="px-3 py-2 font-mono">
                      <button
                        type="button"
                        className="inline-flex cursor-pointer items-center gap-1 text-left text-brand hover:underline disabled:cursor-not-allowed disabled:opacity-50"
                        disabled={actionPending}
                        onClick={() => { if (!actionPending) onOpenNodeManage(); }}
                      >
                        <span className="text-muted">#{n.id}</span>
                        {n.name}
                      </button>
                    </td>
                    <td className="px-3 py-2">
                      <span className="inline-flex min-h-7 items-center rounded-full bg-subtle px-2.5 py-0.5 font-mono text-xs font-bold text-secondary">
                        {n.type.toUpperCase()}
                      </span>
                    </td>
                    <td className="px-3 py-2 font-mono text-muted">
                      {n.host}:{n.port}
                    </td>
                    <td className="px-3 py-2 text-center">
                      <Switch
                        checked={n.enabled}
                        disabled={busyIds.has(n.id) || actionPending}
                        onCheckedChange={(v) => void updateNode(n.id, { enabled: v })}
                        aria-label={n.enabled ? 'Enabled' : 'Disabled'}
                      />
                    </td>
                    <td className="px-2 py-2 text-center">
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon"
                        className="size-7 text-muted hover:text-danger"
                        disabled={busyIds.has(n.id) || actionPending}
                        title={t('nodeMachines.k045')}
                        onClick={() =>
                          void updateNode(n.id, { machine_id: null, enabled: false }, () =>
                            toast.success(t('nodeMachines.k106', { v0: n.name })),
                          )
                        }
                      >
                        <X className="size-3.5" />
                      </Button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          <div className="flex flex-col items-center gap-3 py-8">
            <div className="rounded-full bg-subtle p-3">
              <Server className="size-6 text-muted" />
            </div>
            <p className="text-sm text-muted">{t('nodeMachines.k048')}</p>
            <Button type="button" variant="outline" size="sm" className="gap-1.5" disabled={actionPending} onClick={() => { if (!actionPending) onBindOpen(); }}>
              <Plus className="size-3.5" />
              {t('nodeMachines.k077')}
            </Button>
          </div>
        )}
      </div>
    </section>
  );
}

/** Bind-existing-nodes dialog (original `O3t`). */
function BindDialog({
  machine,
  open,
  onOpenChange,
  mutex,
}: {
  machine: Schemas['ServerMachineDto'] | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  mutex: ActionMutex;
}) {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [search, setSearch] = useState('');
  const [selected, setSelected] = useState<Set<number>>(new Set());
  const [binding, setBinding] = useState(false);
  useMutexPending(mutex, `machine-bind:${machine?.id ?? 'none'}`, binding);

  const allNodesQuery = useQuery({
    queryKey: ['admin', 'nodes'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/manage/getNodes', {
          params: { path: adminPathParams() },
        }),
      ),
    enabled: open,
  });

  const candidates = useMemo(() => {
    const all = (allNodesQuery.data ?? []).filter((n) => n.machine_id == null);
    const kw = search.trim().toLowerCase();
    if (!kw) return all;
    return all.filter(
      (n) =>
        n.name.toLowerCase().includes(kw) ||
        n.host.toLowerCase().includes(kw) ||
        n.type.toLowerCase().includes(kw) ||
        String(n.id).includes(kw),
    );
  }, [allNodesQuery.data, search]);

  // Round-14 C14-P2-4: success path closes with force (the old
  // close() checked `binding` before finally cleared it, so a
  // successful bind never closed the dialog).
  const close = (force = false) => {
    if (binding && !force) return;
    setSelected(new Set());
    setSearch('');
    onOpenChange(false);
  };

  const bind = async () => {
    if (!machine || selected.size === 0 || binding || mutex.pendingRef.current) return;
    const snapshot = new Set(selected);
    setBinding(true);
    const done: number[] = [];
    const failed: number[] = [];
    try {
      // Refetch candidates first: a node bound elsewhere since
      // the dialog opened must not be silently re-bound.
      const fresh = await allNodesQuery.refetch();
      if (fresh.isError) {
        // Refetch failure is reported, not counted as all-failed.
        toast.error(t('nodeMachines.k044'));
        return;
      }
      const stillFree = new Set(
        (fresh.data ?? []).filter((n) => n.machine_id == null).map((n) => n.id),
      );
      for (const id of snapshot) {
        if (!stillFree.has(id)) {
          failed.push(id);
          continue;
        }
        try {
          await unwrapEnvelope(
            await apiClient.POST('/api/v2/{secure_path}/server/manage/update', {
              params: { path: adminPathParams() },
              body: { id, machine_id: machine.id },
            }),
          );
          done.push(id);
        } catch {
          failed.push(id);
        }
      }
      await queryClient.invalidateQueries({ queryKey: ['admin', 'machine-nodes'] });
      await queryClient.invalidateQueries({ queryKey: ['admin', 'nodes'] });
      await queryClient.invalidateQueries({ queryKey: ['admin', 'server-machines'] });
      if (failed.length === 0) {
        toast.success(t('nodeMachines.k043', { v0: done.length, v1: machine.name }));
        setBinding(false);
        close(true);
      } else {
        // Partial failure: report both counts, keep only the
        // failed nodes selected for retry.
        if (done.length > 0) {
          toast.success(t('nodeMachines.k043', { v0: done.length, v1: machine.name }));
        }
        toast.error(`${t('nodeMachines.k044')} (${failed.length})`);
        // Keep failed + any selection changes made in flight.
        setSelected((cur) => {
          const next = new Set(failed);
          for (const id of cur) if (!snapshot.has(id)) next.add(id);
          return next;
        });
      }
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeMachines.k044'));
    } finally {
      setBinding(false);
    }
  };

  return (
    <Dialog open={open} onOpenChange={(o) => !o && close()}>
      <DialogContent className="flex max-h-[80vh] flex-col sm:max-w-lg" disableOverlayDismiss>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2 font-mono text-sm">
            <Plus className="size-4" />
            {t('nodeMachines.k034')}
          </DialogTitle>
          <DialogDescription className="h-11 font-mono text-sm">
            {t('nodeMachines.k035', { v0: machine?.name ?? '' })}
          </DialogDescription>
        </DialogHeader>
        <div className="px-1">
          <div className="relative">
            <Search className="absolute left-2.5 top-2.5 size-3.5 text-muted" />
            <Input
              value={search}
              disabled={binding}
              onChange={(e) => { if (!binding) setSearch(e.target.value); }}
              placeholder={t('nodeMachines.k036')}
              className="h-9 pl-8 font-mono text-xs"
            />
          </div>
        </div>
        <div className="flex-1 overflow-y-auto px-1">
          {allNodesQuery.isLoading ? (
            <div className="space-y-2 py-2">
              <div className="h-10 w-full animate-pulse rounded bg-subtle/50" />
              <div className="h-10 w-full animate-pulse rounded bg-subtle/50" />
              <div className="h-10 w-full animate-pulse rounded bg-subtle/50" />
            </div>
          ) : candidates.length === 0 ? (
            <div className="py-8 text-center font-mono text-xs text-muted">
              {(allNodesQuery.data ?? []).filter((n) => n.machine_id == null).length === 0
                ? t('nodeMachines.k037')
                : t('nodeMachines.k038')}
            </div>
          ) : (
            <div className="space-y-1 py-2">
              <button
                type="button"
                disabled={binding}
                className="flex w-full cursor-pointer items-center gap-3 rounded-md px-2 py-1.5 text-left hover:bg-subtle/50 disabled:cursor-not-allowed disabled:opacity-50"
                onClick={() => { if (binding) return;
                  setSelected(
                    selected.size === candidates.length
                      ? new Set()
                      : new Set(candidates.map((n) => n.id)),
                  );
                }}
              >
                <input
                  type="checkbox"
                  readOnly
                  checked={selected.size === candidates.length && candidates.length > 0}
                  className="size-4 accent-brand"
                />
                <span className="font-mono text-xs text-muted">
                  {t('nodeMachines.k039', { v0: candidates.length })}
                </span>
              </button>
              {candidates.map((n) => (
                <button
                  key={n.id}
                  type="button"
                  disabled={binding}
                  className="flex w-full cursor-pointer items-center gap-3 rounded-md px-2 py-2 text-left hover:bg-subtle/50 disabled:cursor-not-allowed disabled:opacity-50"
                  onClick={() => {
                    if (binding) return;
                    setSelected((prev) => {
                      const next = new Set(prev);
                      if (next.has(n.id)) next.delete(n.id);
                      else next.add(n.id);
                      return next;
                    });
                  }}
                >
                  <input
                    type="checkbox"
                    readOnly
                    checked={selected.has(n.id)}
                    className="size-4 shrink-0 accent-brand"
                  />
                  <span className="flex min-w-0 flex-1 items-center justify-between gap-2">
                    <span className="min-w-0">
                      <span className="flex items-center gap-1.5 truncate font-mono text-xs font-medium text-foreground">
                        <span className="text-muted">#{n.id}</span>
                        {n.name}
                      </span>
                      <span className="text-sm font-semibold text-foreground">
                        {n.host}:{n.port}
                      </span>
                    </span>
                    <span className="inline-flex min-h-7 shrink-0 items-center rounded-full bg-subtle px-2.5 py-0.5 font-mono text-xs font-bold text-secondary">
                      {n.type.toUpperCase()}
                    </span>
                  </span>
                </button>
              ))}
            </div>
          )}
        </div>
        <div className="flex w-full items-center justify-between border-t border-border px-1 pt-3">
          <span className="font-mono text-xs text-muted">
            {t('nodeMachines.k040', { v0: selected.size })}
          </span>
          <div className="flex gap-2">
            <Button type="button" variant="ghost" size="sm" className="h-11 font-mono text-sm" disabled={binding} onClick={() => close()}>
              {t('users.k091')}
            </Button>
            <Button type="button" size="sm" className="h-11 font-mono text-sm" disabled={binding || selected.size === 0} onClick={bind}>
              {binding ? t('nodeMachines.k042') : t('nodeMachines.k041', { v0: selected.size })}
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}

/** Machine detail sheet (original `A3t`): info + load trend + load + token + install + nodes. */
function MachineDetailSheet({
  machine,
  open,
  onOpenChange,
  onEdit,
  onAddNode,
  onOpenNodeManage,
  onRotateToken,
  rotatePending,
  mutex,
  actionPending,
}: {
  machine: Schemas['ServerMachineDto'] | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onEdit: (m: Schemas['ServerMachineDto']) => void;
  onAddNode: (m: Schemas['ServerMachineDto']) => void;
  onOpenNodeManage: (m: Schemas['ServerMachineDto']) => void;
  onRotateToken: (id: number) => void;
  rotatePending: boolean;
  mutex: ActionMutex;
  actionPending: boolean;
}) {
  const [bindOpen, setBindOpen] = useState(false);
  if (!machine) return null;
  const load = parseLoad(machine.load_status);
  const cpuPct = load ? loadPercents(load).cpu : 0;
  const cpuTone = toneFor(cpuPct, 'cpu');
  /* C16-P2-1 (`round16_machines_drawer_guard`): closing the
     detail drawer while toggle/unbind is in flight would
     unmount AssociatedNodesCard and unregister its mutex
     entry, freeing page actions to race the node update. */
  return (
    <Dialog open={open} onOpenChange={(o) => { if (!o && actionPending) return; onOpenChange(o); }}>
      <DrawerContent className="max-w-2xl lg:max-w-4xl">
        <div className="space-y-4 pr-2">
          <div className="space-y-4">
            {/* Info card: ink masthead for the machine */}
            <section className="xb-soft-panel overflow-hidden rounded-[1.25rem]">
              <div className="p-5 sm:p-7">
                <div className="mb-4 h-1 w-12 rounded-full bg-brand" aria-hidden="true" />
                <div className="flex items-center gap-3">
                  <Server className="h-6 w-6 shrink-0 opacity-70" />
                  <DialogTitle className="font-display text-[1.625rem] sm:text-3xl font-[750] tracking-[-0.02em] break-words">
                    {machine.name}
                  </DialogTitle>
                </div>
                <div className="mt-6">
                <div className="flex flex-wrap items-start justify-between gap-4">
                  <div className="space-y-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="inline-flex min-h-8 items-center rounded-full bg-white/8 px-3 py-1 font-mono text-[13px] font-semibold">
                        SID:{machine.id}
                      </span>
                      <StatusBadge machine={machine} />
                      <StatusDot status={cpuTone === 'danger' ? 'offline' : cpuTone === 'warn' ? 'never' : 'online'} />
                      <span className="font-mono text-sm font-semibold opacity-80 tabular-nums">
                        CPU {cpuPct.toFixed(0)}%
                      </span>
                    </div>
                    <div className="flex flex-wrap items-center gap-3 text-sm font-medium opacity-75 tabular-nums">
                      <span>
                        {t('nodeMachines.k011')}: {relativeTime(machine.last_seen_at)}
                      </span>
                      <span>•</span>
                      <span>
                        {t('nodeMachines.k067')}: {machine.servers_count}
                      </span>
                    </div>
                    {machine.notes ? (
                      <p className="max-w-[520px] text-[15px] leading-relaxed opacity-85">{machine.notes}</p>
                    ) : null}
                  </div>
                  <div className="flex flex-wrap gap-2">
                    <Button type="button" className="h-11 gap-1.5 px-4" disabled={actionPending} onClick={() => { if (!actionPending) onAddNode(machine); }}>
                      {t('nodeMachines.k077')}
                      <Plus className="size-4" />
                    </Button>
                    <Button type="button" variant="outline" className="h-11 gap-1.5 px-4" disabled={actionPending} onClick={() => { if (!actionPending) onOpenNodeManage(machine); }}>
                      {t('nodeMachines.k049')}
                      <Eye className="size-4" />
                    </Button>
                    <Button type="button" variant="outline" className="h-11 gap-1.5 px-4" disabled={actionPending} onClick={() => { if (!actionPending) onEdit(machine); }}>
                      <Edit3 className="size-4" />
                      {t('nodeMachines.k016')}
                    </Button>
                  </div>
                </div>
                </div>
              </div>
            </section>

            {/* Load trend + load card */}
            <div className="grid gap-4 xl:grid-cols-[1.3fr_0.7fr]">
              <HistoryChart machineId={machine.id} />
              <LoadCard machine={machine} />
            </div>

            <TokenCard
              machineId={machine.id}
              onReset={() => onRotateToken(machine.id)}
              resetPending={rotatePending}
            />
            <InstallCard machineId={machine.id} resetPending={rotatePending} />
            <AssociatedNodesCard
              machine={machine}
              onBindOpen={() => setBindOpen(true)}
              onOpenNodeManage={() => onOpenNodeManage(machine)}
              mutex={mutex}
              actionPending={actionPending}
            />
          </div>
        </div>
      </DrawerContent>
      <BindDialog machine={machine} open={bindOpen} onOpenChange={setBindOpen} mutex={mutex} />
    </Dialog>
  );
}

export function NodeMachinesPage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const navigate = useNavigate();

  const [search, setSearch] = useState('');
  const [statusFilter, setStatusFilter] = useState<string>('ALL');
  const [nodeFilter, setNodeFilter] = useState<string>('ALL');
  const [detailMachine, setDetailMachine] = useState<Schemas['ServerMachineDto'] | null>(null);
  const [editOpen, setEditOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['ServerMachineDto'] | null>(null);
  const [deleteMachine, setDeleteMachine] = useState<Schemas['ServerMachineDto'] | null>(null);
  const [createdCreds, setCreatedCreds] = useState<{ token: string; command: string; session: number } | null>(null);
  const editSessionRef = useRef(0);
  const machineMutex = useActionMutex();

  const form = useForm<MachineFormValues>({
    resolver: zodResolver(machineSchema),
    defaultValues: { name: '', notes: '', isActive: true },
  });

  const machinesQuery = useQuery({
    queryKey: ['admin', 'server-machines'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/machine/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
    refetchInterval: pollingInterval(60_000),
  });

  const saveMutation = useMutation({
    mutationFn: async (vars: { values: MachineFormValues; id: number | null; session: number }) => {
      const { values } = vars;
      const res = await unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/machine/save', {
          params: { path: adminPathParams() },
          body: {
            id: vars.id,
            name: values.name,
            notes: values.notes.trim() || null,
            is_active: values.isActive,
          },
        }),
      );
      return res as unknown;
    },
    onSuccess: async (res, vars) => {
      await queryClient.invalidateQueries({ queryKey: ['admin', 'server-machines'] });
      const sameSession = editSessionRef.current === vars.session;
      if (vars.id !== null) {
        if (sameSession) setEditOpen(false);
        toast.success(t('nodeMachines.k097'));
      } else {
        const created = res as { id?: number; token?: string; install_command?: string };
        if (created?.token && created?.install_command) {
          if (sameSession) {
            setCreatedCreds({ token: created.token, command: created.install_command, session: vars.session });
          }
          toast.success(t('nodeMachines.k096'));
        } else {
          if (sameSession) setEditOpen(false);
          toast.success(t('nodeMachines.k096'));
        }
      }
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeMachines.k098'));
    },
  });

  const rotateTokenMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/machine/resetToken', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'machine-install'] });
      toast.success(t('nodeMachines.k003'));
    },
  });

  const dropMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/machine/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: (_data, id) => {
      setDeleteMachine((cur) => (cur?.id === id ? null : cur));
      setDetailMachine((cur) => (cur && cur.id === id ? null : cur));
      void queryClient.invalidateQueries({ queryKey: ['admin', 'server-machines'] });
      toast.success(t('nodeMachines.k004'));
    },
  });

  const machinePending = useMutexPendingList(machineMutex, 'node-machines', [
    saveMutation.isPending,
    rotateTokenMutation.isPending,
    dropMutation.isPending,
  ]);

  const openEdit = (machine: Schemas['ServerMachineDto'] | null) => {
    if (machineMutex.pendingRef.current) return;
    editSessionRef.current += 1;
    setEditing(machine);
    setCreatedCreds(null);
    form.reset({
      name: machine?.name ?? '',
      notes: machine?.notes ?? '',
      isActive: machine?.is_active ?? true,
    });
    setEditOpen(true);
  };

  const handleCopy = async (text: string, okMsg?: string) => {
    try {
      if (!(await copyTextToClipboard(text))) throw new Error('copy failed');
      toast.success(okMsg ?? t('nodeMachines.k005'));
    } catch {
      toast.error(t('nodeMachines.k006'));
    }
  };

  const filteredMachines = useMemo(() => {
    const kw = search.trim().toLowerCase();
    return (machinesQuery.data ?? []).filter((m) => {
      if (kw) {
        const hay = [m.name, m.notes ?? '', `sid:${m.id}`, String(m.id)].join(' ').toLowerCase();
        if (!hay.includes(kw)) return false;
      }
      if (statusFilter !== 'ALL' && machineStatusOf(m) !== statusFilter) return false;
      if (nodeFilter === 'with_nodes' && !(m.servers_count > 0)) return false;
      if (nodeFilter === 'idle_nodes' && m.servers_count > 0) return false;
      if (nodeFilter === 'high_load' && !isHighLoad(m)) return false;
      return true;
    });
  }, [machinesQuery.data, search, statusFilter, nodeFilter]);

  const filtersActive = search.trim() !== '' || statusFilter !== 'ALL' || nodeFilter !== 'ALL';
  const onlineCount = (machinesQuery.data ?? []).filter((m) => machineStatusOf(m) === 'online').length;
  const totalCount = (machinesQuery.data ?? []).length;
  const highLoadCount = (machinesQuery.data ?? []).filter(isHighLoad).length;

  const columns = useMemo<ColumnDef<Schemas['ServerMachineDto']>[]>(
    () => [
      {
        accessorKey: 'name',
        header: t('nodeMachines.k007'),
        cell: ({ row }) => {
          const m = row.original;
          const status = machineStatusOf(m);
          return (
            <div className="flex min-w-[260px] items-start gap-3">
              <div className="mt-0.5 rounded-2xl bg-brand-soft p-3">
                <Server className="h-5 w-5 text-brand" />
              </div>
              <div className="min-w-0 space-y-2">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="max-w-[240px] truncate text-base font-bold text-foreground">{m.name}</span>
                  <StatusDot status={status} />
                  <span className="inline-flex min-h-7 items-center rounded-full bg-subtle px-2.5 py-0.5 font-mono text-xs font-semibold text-secondary">
                    SID:{m.id}
                  </span>
                  {isHighLoad(m) ? (
                    <span className="inline-flex min-h-7 items-center rounded-full bg-warning/10 px-2.5 py-0.5 text-xs font-bold text-warning dark:text-warning-bright">
                      {t('nodeMachines.k058')}
                    </span>
                  ) : null}
                </div>
                <div className="flex flex-wrap items-center gap-2 text-sm font-medium text-secondary tabular-nums">
                  <StatusBadge machine={m} />
                  <span>•</span>
                  <span>
                    {t('nodeMachines.k011')}: {relativeTime(m.last_seen_at)}
                  </span>
                  <span>•</span>
                  <span>
                    {t('nodeMachines.k067')}: {m.servers_count}
                  </span>
                </div>
                {m.notes ? (
                  <p className="max-w-[420px] truncate text-sm text-secondary">{m.notes}</p>
                ) : null}
              </div>
            </div>
          );
        },
      },
      {
        id: 'status',
        header: t('nodeMachines.k054'),
        cell: ({ row }) => <StatusBadge machine={row.original} />,
      },
      {
        id: 'load',
        header: t('nodeMachines.k068'),
        cell: ({ row }) => {
          const load = parseLoad(row.original.load_status);
          if (!load) {
            return <span className="text-sm font-medium text-secondary">{t('nodeMachines.k069')}</span>;
          }
          const p = loadPercents(load);
          return (
            <div className="w-[200px] space-y-2.5">
              <LoadBar label="CPU" value={p.cpu} kind="cpu" icon={<Cpu className="size-4" />} />
              <LoadBar label="MEM" value={p.mem} kind="mem" icon={<MemoryStick className="size-4" />} />
              <div className="flex items-center justify-between text-xs font-semibold text-secondary">
                <span className="flex items-center gap-1.5">
                  <HardDrive className="size-4" /> DISK
                </span>
                <span className="font-mono text-sm text-foreground tabular-nums">
                  {formatBytes(load.diskUsed)} / {formatBytes(load.diskTotal)}
                </span>
              </div>
            </div>
          );
        },
      },
      {
        id: 'relation',
        header: t('nodeMachines.k067'),
        cell: ({ row }) => {
          const m = row.original;
          return (
            <div className="min-w-[140px] space-y-2">
              <div className="flex items-center gap-2">
                <div className="font-display text-3xl font-[750] text-foreground tabular-nums">{m.servers_count}</div>
                <div className="text-sm font-medium text-secondary">
                  {m.servers_count > 0 ? t('nodeMachines.k056') : t('nodeMachines.k057')}
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="h-11 gap-1.5 px-4 text-sm"
                onClick={() => setDetailMachine(m)}
              >
                <Eye className="size-4" />
                {t('nodeMachines.k072')}
              </Button>
            </div>
          );
        },
      },
      {
        id: 'last_seen',
        header: t('nodeMachines.k011'),
        cell: ({ row }) => {
          const m = row.original;
          const load = parseLoad(m.load_status);
          return (
            <div className="space-y-1 text-sm">
              <div className="font-display text-xl font-[750] text-foreground tabular-nums">{relativeTime(m.last_seen_at)}</div>
              <div className="font-medium text-secondary tabular-nums">
                {load?.updatedAt
                  ? `${t('nodeMachines.k071')}: ${relativeTime(load.updatedAt)}`
                  : t('nodeMachines.k069')}
              </div>
              <div className="text-[13px] font-medium text-secondary tabular-nums">{formatDateTime(m.last_seen_at)}</div>
            </div>
          );
        },
      },
      {
        id: 'actions',
        header: t('common.actions'),
        enableSorting: false,
        cell: ({ row }) => {
          const m = row.original;
          return (
            <div className="flex items-center justify-end gap-1">
              <Button
                type="button"
                variant="ghost"
                size="icon"
                className="h-11 w-11"
                onClick={() => setDetailMachine(m)}
                title={t('nodeMachines.k072')}
              >
                <Eye className="h-5 w-5" />
              </Button>
              <Button
                type="button"
                variant="ghost"
                size="icon"
                className="h-11 w-11"
                disabled={machinePending}
                onClick={() => { if (!machinePending) openEdit(m); }}
                title={t('nodeMachines.k016')}
              >
                <Edit3 className="h-5 w-5" />
              </Button>
              <Button
                type="button"
                variant="ghost"
                size="icon"
                className="h-11 w-11 text-danger hover:text-danger"
                disabled={machinePending}
                onClick={() => { if (!machinePending) setDeleteMachine(m); }}
                title={t('nodeMachines.k004')}
              >
                <Trash2 className="h-5 w-5" />
              </Button>
            </div>
          );
        },
      },
    ],
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [machinePending],
  );

  return (
    <div className="space-y-6">
      <PageHero
        title={t('nodeMachines.k112')}
        description={t('nodeMachines.k113')}
        statValue={`${onlineCount} / ${totalCount}`}
        statLabel={t('nodeMachines.k063')}
        actions={
          <Button type="button" disabled={machinePending} onClick={() => { if (!machinePending) openEdit(null); }}>
            <Plus className="h-4 w-4" />
            <span>{t('nodeMachines.k015')}</span>
          </Button>
        }
      />

      <OverviewStrip machines={machinesQuery.data ?? []} />

      {/* Fleet rail + machine table */}
      <div className="grid items-start gap-6 xl:grid-cols-[340px_minmax(0,1fr)]">
        <aside className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
          <div className="space-y-3 p-5 sm:p-6">
            <div className="relative w-full">
              <Search className="pointer-events-none absolute top-1/2 left-3.5 h-5 w-5 -translate-y-1/2 text-muted" />
              <Input
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                placeholder={t('nodeMachines.k053')}
                className={cn(
                  'h-11 pl-11 text-[15px] font-medium',
                  filtersActive && 'border-brand/50 ring-1 ring-brand/20',
                )}
              />
            </div>
            <div className="grid grid-cols-2 gap-2.5">
              <Select
                value={statusFilter}
                onChange={(e) => setStatusFilter(e.target.value)}
                className="h-11 w-full text-sm font-medium"
                aria-label={t('nodeMachines.k054')}
              >
                <option value="ALL">{t('nodeMachines.k054')}</option>
                <option value="online">{t('nodeMachines.k051')}</option>
                <option value="offline">{t('nodeMachines.k052')}</option>
                <option value="inactive">{t('nodeMachines.k114')}</option>
                <option value="never">{t('nodeMachines.k070')}</option>
              </Select>
              <Select
                value={nodeFilter}
                onChange={(e) => setNodeFilter(e.target.value)}
                className="h-11 w-full text-sm font-medium"
                aria-label={t('nodeMachines.k055')}
              >
                <option value="ALL">{t('nodeMachines.k055')}</option>
                <option value="with_nodes">{t('nodeMachines.k056')}</option>
                <option value="idle_nodes">{t('nodeMachines.k057')}</option>
                <option value="high_load">{t('nodeMachines.k058')}</option>
              </Select>
            </div>
            {filtersActive && (
              <Button
                type="button"
                variant="ghost"
                className="h-11 w-full px-3 text-sm"
                onClick={() => {
                  setSearch('');
                  setStatusFilter('ALL');
                  setNodeFilter('ALL');
                }}
              >
                {t('nodeMachines.k059')}
                <X className="ml-2 h-4 w-4" />
              </Button>
            )}
            <div className="flex flex-wrap items-center gap-2 pt-1">
              <span className="inline-flex min-h-9 items-center rounded-full bg-subtle px-3.5 py-1.5 font-mono text-sm font-semibold text-foreground tabular-nums">
                {t('nodeMachines.k051')}: {onlineCount}/{totalCount}
              </span>
              <span className="inline-flex min-h-9 items-center rounded-full bg-subtle px-3.5 py-1.5 font-mono text-sm font-semibold text-foreground tabular-nums">
                {t('nodeMachines.k058')}: {highLoadCount}
              </span>
            </div>
            <p className="text-sm leading-relaxed font-medium text-secondary">
              {t('nodeMachines.k060')}
            </p>
          </div>

          <div className="border-t border-border">
            {filteredMachines.length === 0 ? (
              <p className="px-5 py-6 text-[15px] font-medium text-secondary sm:px-6">
                {t('common.noRecords')}
              </p>
            ) : (
              filteredMachines.map((m) => {
                const load = parseLoad(m.load_status);
                return (
                  <button
                    key={m.id}
                    type="button"
                    onClick={() => setDetailMachine(m)}
                    className="flex min-h-16 w-full cursor-pointer items-center gap-3.5 border-b border-border px-5 py-3.5 text-left transition-colors last:border-b-0 hover:bg-subtle/50 sm:px-6"
                  >
                    <StatusDot status={machineStatusOf(m)} />
                    <span className="min-w-0 flex-1">
                      <span className="block truncate text-[15px] font-bold text-foreground">
                        {m.name}
                      </span>
                      <span className="mt-0.5 block text-[13px] font-medium text-secondary tabular-nums">
                        {t('nodeMachines.k011')}: {relativeTime(m.last_seen_at)} ·{' '}
                        {t('nodeMachines.k067')}: {m.servers_count}
                      </span>
                    </span>
                    {load ? (
                      <span className="shrink-0 font-mono text-sm font-semibold text-secondary tabular-nums">
                        CPU {load.cpu.toFixed(0)}%
                      </span>
                    ) : null}
                  </button>
                );
              })
            )}
          </div>
        </aside>

        <DataTable columns={columns} data={filteredMachines} isLoading={machinesQuery.isLoading} />
      </div>

      {/* Create / Edit Machine Dialog (original `n3t`) */}
      <Dialog
        open={editOpen}
        onOpenChange={(o) => {
          if (!o) {
            if (machinePending) return;
            setEditOpen(false);
            setCreatedCreds(null);
          }
        }}
      >
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('nodeMachines.k016') : t('nodeMachines.k015')}</DialogTitle>
            <DialogDescription>
              {editing ? t('nodeMachines.k108') : t('nodeMachines.k107')}
            </DialogDescription>
          </DialogHeader>
          {createdCreds && createdCreds.session === editSessionRef.current ? (
            <div className="space-y-4">
              <p className="text-sm leading-relaxed font-medium text-secondary">{t('nodeMachines.k087')}</p>
              <div className="space-y-1.5">
                <Label>{t('nodeMachines.k078')}</Label>
                <div className="flex items-center gap-2">
                  <Input readOnly value={createdCreds.token} className="h-11 font-mono text-sm" />
                  <Button type="button" variant="outline" onClick={() => void handleCopy(createdCreds.token, t('nodeMachines.k085'))}>
                    <Copy className="h-3.5 w-3.5" />
                  </Button>
                </div>
              </div>
              <div className="space-y-1.5">
                <Label>{t('nodeMachines.k088')}</Label>
                <pre className="whitespace-pre-wrap break-all rounded-2xl border border-border bg-subtle p-4 font-mono text-sm leading-relaxed text-foreground">
                  {createdCreds.command}
                </pre>
                <Button type="button" className="w-full" onClick={() => void handleCopy(createdCreds.command, t('nodeMachines.k091'))}>
                  <Copy className="h-4 w-4" />
                  <span>{t('nodeMachines.k090')}</span>
                </Button>
              </div>
              <div className="flex justify-end">
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => {
                    setEditOpen(false);
                    setCreatedCreds(null);
                  }}
                >
                  {t('users.k091')}
                </Button>
              </div>
            </div>
          ) : (
            <form onSubmit={form.handleSubmit((vals) => { if (!machinePending) saveMutation.mutate({ values: vals, id: editing?.id ?? null, session: editSessionRef.current }); })} className="space-y-4">
              {/* Round-17 C17-P2-1: freeze while saving. */}
              <fieldset disabled={machinePending} className="min-w-0 space-y-4">
              <div className="space-y-1.5">
                <Label className="text-sm font-semibold text-foreground">{t('nodeMachines.k007')}</Label>
                <Input placeholder={t('nodeMachines.k110')} {...form.register('name')} className="h-11 w-full text-[15px] font-medium" />
              </div>
              <div className="space-y-1.5">
                <Label className="text-sm font-semibold text-foreground">{t('nodeMachines.k018')}</Label>
                <Textarea rows={3} placeholder={t('nodeMachines.k111')} {...form.register('notes')} className="w-full resize-none text-[15px] font-medium" />
              </div>
              <div className="flex flex-row items-center justify-between rounded-lg border border-border p-3">
                <div className="space-y-0.5">
                  <Label className="text-sm font-semibold text-foreground">{t('nodeMachines.k020')}</Label>
                  <p className="text-sm font-medium text-secondary">{t('nodeMachines.k109')}</p>
                </div>
                <Switch
                  checked={form.watch('isActive')}
                  onCheckedChange={(v) => form.setValue('isActive', v)}
                />
              </div>
              <div className="flex flex-row items-center justify-end gap-3 border-t border-border bg-subtle/20 px-2 py-4">
                <Button type="button" variant="ghost" className="h-11 px-5 text-sm" disabled={machinePending} onClick={() => { if (!machinePending) setEditOpen(false); }}>
                  {t('users.k091')}
                </Button>
                <Button type="submit" disabled={machinePending} className="h-11 px-5 text-sm">
                  {t('nodeGroups.k014')}
                </Button>
              </div>
              </fieldset>
            </form>
          )}
        </DialogContent>
      </Dialog>

      {/* Delete confirm (original `messages.deleteConfirm`) */}
      <Dialog open={deleteMachine !== null} onOpenChange={(o) => { if (!o && !machinePending) setDeleteMachine(null); }}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t('nodeMachines.k094')}</DialogTitle>
            <DialogDescription>{t('nodeMachines.k095')}</DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" disabled={machinePending} onClick={() => { if (!machinePending) setDeleteMachine(null); }}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={machinePending}
              onClick={() => { if (!machinePending && deleteMachine) dropMutation.mutate(deleteMachine.id); }}
            >
              {t('common.delete')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      <MachineDetailSheet
        machine={detailMachine}
        open={detailMachine !== null}
        onOpenChange={(o) => { if (!o && !machinePending) setDetailMachine(null); }}
        onEdit={(m) => openEdit(m)}
        onAddNode={() => {
          if (machinePending) return;
          setDetailMachine(null);
          void navigate({ to: '/nodes' });
        }}
        onOpenNodeManage={() => {
          if (machinePending) return;
          setDetailMachine(null);
          void navigate({ to: '/nodes' });
        }}
        onRotateToken={(id) => { if (!machinePending) rotateTokenMutation.mutate(id); }}
        rotatePending={machinePending}
        mutex={machineMutex}
        actionPending={machinePending}
      />
    </div>
  );
}
