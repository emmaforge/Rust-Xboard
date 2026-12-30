import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Ban, Flame, ShieldAlert, ShieldCheck } from 'lucide-react';
import { useMemo, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { Switch, Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/controls';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

type EventRow = Schemas['SubscribeRiskEventItemDto'];
// C15-P2-6 (`round15_config_numeric_strict`)
type RiskForm = Omit<
  Schemas['SubscribeRiskConfigDto'],
  | 'max_unique_ips'
  | 'ip_window_seconds'
  | 'ip_block_seconds'
  | 'max_pulls'
  | 'rate_window_seconds'
  | 'rate_block_seconds'
  | 'burn_delay_seconds'
> & {
  max_unique_ips: number | string;
  ip_window_seconds: number | string;
  ip_block_seconds: number | string;
  max_pulls: number | string;
  rate_window_seconds: number | string;
  rate_block_seconds: number | string;
  burn_delay_seconds: number | string;
};
function strictInt(raw: number | string, lo: number, hi: number): number | null {
  const text = String(raw).trim();
  if (!/^\d+$/.test(text)) return null;
  const n = Number(text);
  return n >= lo && n <= hi ? n : null;
}

// C16-P2-5 (`round16_raw_snapshot_normalize`): raw-text numeric
// fields ("5") must compare equal to the converted body (5),
// otherwise the form never clears after a successful save.
function sameConfigSnapshot(
  cur: Record<string, unknown>,
  body: Record<string, unknown>,
): boolean {
  const numericKeys = new Set(['max_unique_ips','ip_window_seconds','ip_block_seconds','max_pulls','rate_window_seconds','rate_block_seconds','burn_delay_seconds']);
  const keys = new Set([...Object.keys(cur), ...Object.keys(body)]);
  for (const k of keys) {
    const a = cur[k];
    const b = body[k];
    if (numericKeys.has(k)) {
      if (String(a).trim() === '' || Number(String(a).trim()) !== b) return false;
    } else if (JSON.stringify(a) !== JSON.stringify(b)) {
      return false;
    }
  }
  return true;
}
type BurnRow = Schemas['SubscribeRiskBurnItemDto'];

function reasonLabel(reason: string): string {
  switch (reason) {
    case 'ua_blacklist':
      return t('subscribeRisk.k001');
    case 'ip_limit':
      return t('subscribeRisk.k002');
    case 'rate_limit':
      return t('subscribeRisk.k003');
    case 'unknown_ip':
      return t('subscribeRisk.k086');
    case 'evaluation_error':
      return t('subscribeRisk.k087');
    case 'subscription_failed':
      return t('subscribeRisk.k088');
    default:
      return reason || '—';
  }
}

function decisionLabel(decision: string): string {
  switch (decision) {
    case 'allow':
      return t('subscribeRisk.k066');
    case 'deny':
      return t('subscribeRisk.k067');
    case 'failed':
      return t('subscribeRisk.k068');
    default:
      return decision || '—';
  }
}

function burnStatusLabel(status: string): string {
  switch (status) {
    case 'pending':
      return t('subscribeRisk.k016');
    case 'rotated':
      return t('subscribeRisk.k017');
    case 'cancelled':
      return t('subscribeRisk.k018');
    default:
      return status || '—';
  }
}

function dateToStartTs(date: string): number | undefined {
  if (!date) return undefined;
  return Math.floor(new Date(`${date}T00:00:00+08:00`).getTime() / 1000);
}

function dateToEndTs(date: string): number | undefined {
  if (!date) return undefined;
  return Math.floor(new Date(`${date}T23:59:59+08:00`).getTime() / 1000);
}

export function SubscribeRiskPage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [tab, setTab] = useState<'events' | 'burns' | 'config'>('events');

  // --- 风控事件 filters ---
  const [eventsPage, setEventsPage] = useState(1);
  const [eventsKeyword, setEventsKeyword] = useState('');
  const [eventsDecision, setEventsDecision] = useState<'all' | 'allow' | 'deny' | 'failed'>('all');
  const [eventsReason, setEventsReason] = useState<
    | 'all'
    | 'ua_blacklist'
    | 'ip_limit'
    | 'rate_limit'
    | 'unknown_ip'
    | 'evaluation_error'
    | 'subscription_failed'
  >('all');
  const [eventsStart, setEventsStart] = useState('');
  const [eventsEnd, setEventsEnd] = useState('');

  // --- 阅后即焚 filters ---
  const [burnsPage, setBurnsPage] = useState(1);
  const [burnsKeyword, setBurnsKeyword] = useState('');
  const [burnsStatus, setBurnsStatus] = useState<'all' | 'pending' | 'rotated' | 'cancelled'>('all');

  // --- 详情抽屉 / 确认框 ---
  const [detailEvent, setDetailEvent] = useState<EventRow | null>(null);
  const [cleanDays, setCleanDays] = useState('30');
  const [confirmClean, setConfirmClean] = useState(false);
  // C16-P2-4 (`round16_dialog_session`)
  const cleanSessionRef = useRef(0);

  const invalidateRisk = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'subscribe-risk'] });
  };

  const dashboardQuery = useQuery({
    queryKey: ['admin', 'subscribe-risk', 'dashboard'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-risk/dashboard', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const eventsQuery = useQuery({
    queryKey: [
      'admin',
      'subscribe-risk',
      'events',
      eventsPage,
      eventsKeyword.trim(),
      eventsDecision,
      eventsReason,
      eventsStart,
      eventsEnd,
    ],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-risk/events', {
          params: {
            path: adminPathParams(),
            query: {
              current: eventsPage,
              page_size: 15,
              keyword: eventsKeyword.trim() || undefined,
              decision: eventsDecision === 'all' ? undefined : eventsDecision,
              reason: eventsReason === 'all' ? undefined : eventsReason,
              start_ts: dateToStartTs(eventsStart),
              end_ts: dateToEndTs(eventsEnd),
            },
          },
        }),
      ),
  });

  const burnsQuery = useQuery({
    queryKey: [
      'admin',
      'subscribe-risk',
      'burns',
      burnsPage,
      burnsKeyword.trim(),
      burnsStatus,
    ],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-risk/burns', {
          params: {
            path: adminPathParams(),
            query: {
              current: burnsPage,
              page_size: 15,
              keyword: burnsKeyword.trim() || undefined,
              status: burnsStatus === 'all' ? undefined : burnsStatus,
            },
          },
        }),
      ),
  });

  const configQuery = useQuery({
    queryKey: ['admin', 'subscribe-risk', 'config'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-risk/config', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const [configForm, setConfigForm] = useState<RiskForm | null>(null);
  const config = configForm ?? configQuery.data ?? null;

  const cleanMutation = useMutation({
    mutationFn: async (vars: { days: number; session: number }) => {
      const endAt = Math.floor(Date.now() / 1000) - vars.days * 86400;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-risk/clean-events', {
          params: { path: adminPathParams() },
          body: { start_at: 0, end_at: endAt },
        }),
      );
    },
    onSuccess: (data, vars) => {
      const deleted = (data as unknown as { deleted?: number } | null)?.deleted ?? 0;
      toast.success(t('subscribeRisk.k060', { v0: deleted }));
      if (cleanSessionRef.current === vars.session) setConfirmClean(false);
      invalidateRisk();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('subscribeRisk.k061'));
    },
  });

  const cancelBurnMutation = useMutation({
    mutationFn: async (userId: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-risk/cancel-burn', {
          params: { path: adminPathParams() },
          body: { user_id: userId },
        }),
      ),
    onSuccess: (data) => {
      const cancelled = (data as unknown as { cancelled?: boolean } | null)?.cancelled;
      if (cancelled) {
        toast.success(t('subscribeRisk.k078'));
      }
      invalidateRisk();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('subscribeRisk.k079'));
    },
  });

  const saveConfigMutation = useMutation({
    mutationFn: async (body: Schemas['SubscribeRiskConfigDto']) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-risk/config', {
          params: { path: adminPathParams() },
          body,
        }),
      ),
    onSuccess: (_data, body) => {
      toast.success(t('subscribeRisk.k026'));
      // Round-14 C14-P2-5: snapshot compare, in-flight edits stay.
      setConfigForm((cur) =>
        cur !== null &&
        sameConfigSnapshot(
          cur as unknown as Record<string, unknown>,
          body as unknown as Record<string, unknown>,
        )
          ? null
          : cur,
      );
      invalidateRisk();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('subscribeRisk.k027'));
    },
  });

  const eventColumns = useMemo<ColumnDef<EventRow>[]>(
    () => [
      {
        accessorKey: 'created_at',
        header: t('common.time'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-sm font-medium">
            {row.original.email ?? '—'}
            <span className="ml-1 text-secondary">#{row.original.user_id}</span>
          </span>
        ),
      },
      {
        accessorKey: 'ip',
        header: 'IP',
        cell: ({ row }) => (
          <span className="font-mono text-sm text-secondary">{row.original.ip ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'ip_region',
        header: t('subscribeGuard.k010'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{row.original.ip_region ?? t('common.unknown')}</span>
        ),
      },
      {
        accessorKey: 'decision',
        header: t('subscribeRisk.k069'),
        cell: ({ row }) => (
          <span
            className={
              row.original.decision === 'deny'
                ? 'rounded bg-danger/10 px-2 py-0.5 text-sm font-medium text-danger'
                : row.original.decision === 'failed'
                  ? 'rounded bg-warning/10 px-2.5 py-1 text-sm font-semibold text-warning'
                  : 'rounded bg-success/10 px-2.5 py-1 text-sm font-semibold text-success'
            }
          >
            {decisionLabel(row.original.decision)}
          </span>
        ),
      },
      {
        accessorKey: 'reason',
        header: t('subscribeRisk.k021'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{reasonLabel(row.original.reason)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <div className="flex items-center gap-1">
            <Button
              type="button"
              variant="ghost"
              onClick={(e) => {
                e.stopPropagation();
                setDetailEvent(row.original);
              }}
            >
              {t('subscribeRisk.k022')}
            </Button>
          </div>
        ),
      },
    ],
    [],
  );

  const burnColumns = useMemo<ColumnDef<BurnRow>[]>(
    () => [
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-sm font-medium">
            {row.original.email ?? '—'}
            <span className="ml-1 text-secondary">#{row.original.user_id}</span>
          </span>
        ),
      },
      {
        accessorKey: 'first_success_at',
        header: t('subscribeRisk.k072'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">
            {formatDateTime(row.original.first_success_at)}
          </span>
        ),
      },
      {
        accessorKey: 'expires_at',
        header: t('subscribeRisk.k073'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">
            {formatDateTime(row.original.expires_at)}
          </span>
        ),
      },
      {
        accessorKey: 'status',
        header: t('subscribeRisk.k076'),
        cell: ({ row }) => (
          <span
            className={
              row.original.status === 'pending'
                ? 'rounded bg-warning/10 px-2.5 py-1 text-sm font-semibold text-warning'
                : row.original.status === 'rotated'
                  ? 'rounded bg-success/10 px-2.5 py-1 text-sm font-semibold text-success'
                  : 'rounded bg-danger/10 px-2 py-0.5 text-sm font-medium text-danger'
            }
          >
            {burnStatusLabel(row.original.status)}
          </span>
        ),
      },
      {
        accessorKey: 'rotated_at',
        header: t('subscribeRisk.k074'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">
            {row.original.rotated_at ? formatDateTime(row.original.rotated_at) : '—'}
          </span>
        ),
      },
      {
        accessorKey: 'cancelled_at',
        header: t('subscribeRisk.k075'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">
            {row.original.cancelled_at ? formatDateTime(row.original.cancelled_at) : '—'}
          </span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <div className="flex items-center gap-1">
            {row.original.status === 'pending' && (
              <Button
                type="button"
                variant="ghost"
                disabled={cancelBurnMutation.isPending}
                onClick={(e) => {
                  e.stopPropagation();
                  cancelBurnMutation.mutate(row.original.user_id);
                }}
              >
                {t('subscribeRisk.k077')}
              </Button>
            )}
          </div>
        ),
      },
    ],
    [cancelBurnMutation.isPending],
  );

  const d = dashboardQuery.data;
  const statCards = [
    { label: t('subscribeRisk.k007'), value: d?.today_allowed ?? 0, icon: ShieldCheck, hint: t('subscribeRisk.k008') },
    { label: t('subscribeRisk.k009'), value: d?.today_blocked ?? 0, icon: Ban, hint: t('subscribeRisk.k010') },
    { label: t('subscribeRisk.k011'), value: d?.pending_burns ?? 0, icon: Flame, hint: t('subscribeRisk.k012') },
    { label: t('subscribeRisk.k013'), value: d?.total_events ?? 0, icon: ShieldAlert, hint: t('subscribeRisk.k014') },
  ];

  const numField = (
    label: string,
    value: number | string,
    min: number,
    onChange: (v: string) => void,
  ) => (
    <div>
      <Label>{label}</Label>
      <Input
        type="number"
        min={min}
        value={value}
        onChange={(e) => onChange(e.target.value)}
      />
    </div>
  );

  return (
    <div className="space-y-6">
      
      <PageHero
        title={t('shell.k020')}
        description={t('subscribeRisk.k062')}
        statValue={d?.today_blocked ?? '—'}
        statLabel={t('subscribeRisk.k009')}
      />

      {/* Shield strip: ruled paper ledger, blocked cell in ink */}
      <section className="overflow-hidden rounded-[1.25rem] border border-border bg-surface">
        <div className="grid grid-cols-2 gap-px bg-border lg:grid-cols-4">
          {statCards.map((card, i) => (
            <div
              key={card.label}
              className={
                i === 1
                  ? 'xb-hero-stat p-5 sm:p-6'
                  : 'bg-surface p-5 sm:p-6'
              }
            >
              <div className="flex items-center justify-between gap-2">
                <span
                  className={
                    i === 1
                      ? 'xb-hero-stat-label text-sm font-semibold'
                      : 'text-sm font-semibold text-secondary'
                  }
                >
                  {card.label}
                </span>
                <card.icon className={`h-4 w-4 shrink-0 ${i === 1 ? 'text-brand-bright' : 'text-brand'}`} />
              </div>
              <div className="mt-3 font-display text-[2.25rem] leading-none font-[750] tabular-nums">
                {card.value}
              </div>
              <p
                className={
                  i === 1
                    ? 'xb-hero-stat-label mt-2 text-sm leading-relaxed'
                    : 'mt-2 text-sm leading-relaxed text-secondary'
                }
              >
                {card.hint}
              </p>
            </div>
          ))}
        </div>
      </section>

      <Tabs value={tab} onValueChange={(v) => setTab(v as typeof tab)}>
        <TabsList>
          <TabsTrigger value="events">{t('subscribeRisk.k005')}</TabsTrigger>
          <TabsTrigger value="burns">{t('subscribeRisk.k015')}</TabsTrigger>
          <TabsTrigger value="config">{t('subscribeRisk.k006')}</TabsTrigger>
        </TabsList>

        <TabsContent value="events" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
            <div className="w-64">
              <Input
                placeholder={t('subscribeRisk.k019')}
                value={eventsKeyword}
                onChange={(e) => {
                  setEventsKeyword(e.target.value);
                  setEventsPage(1);
                }}
              />
            </div>
            <Select
              className="w-32"
              value={eventsDecision}
              onChange={(e) => {
                setEventsDecision(e.target.value as typeof eventsDecision);
                setEventsPage(1);
              }}
            >
              <option value="all">{t('subscribeRisk.k065')}</option>
              <option value="allow">{t('subscribeRisk.k066')}</option>
              <option value="deny">{t('subscribeRisk.k067')}</option>
              <option value="failed">{t('subscribeRisk.k068')}</option>
            </Select>
            <Select
              className="w-40"
              value={eventsReason}
              onChange={(e) => {
                setEventsReason(e.target.value as typeof eventsReason);
                setEventsPage(1);
              }}
            >
              <option value="all">{t('subscribeRisk.k020')}</option>
              <option value="ua_blacklist">{t('subscribeRisk.k001')}</option>
              <option value="ip_limit">{t('subscribeRisk.k002')}</option>
              <option value="rate_limit">{t('subscribeRisk.k003')}</option>
              <option value="unknown_ip">{t('subscribeRisk.k086')}</option>
              <option value="evaluation_error">{t('subscribeRisk.k087')}</option>
              <option value="subscription_failed">{t('subscribeRisk.k088')}</option>
            </Select>
            <Input
              type="date"
              className="w-40"
              value={eventsStart}
              onChange={(e) => {
                setEventsStart(e.target.value);
                setEventsPage(1);
              }}
            />
            <span className="text-sm text-secondary">{t('subscribeRisk.k063')}</span>
            <Input
              type="date"
              className="w-40"
              value={eventsEnd}
              onChange={(e) => {
                setEventsEnd(e.target.value);
                setEventsPage(1);
              }}
            />
            <div className="ml-auto flex items-center gap-2">
              <Input
                className="w-24"
                value={cleanDays}
                onChange={(e) => setCleanDays(e.target.value.replace(/[^0-9]/g, ''))}
                placeholder={t('subscribeRisk.k064')}
              />
              <Button
                type="button"
                variant="outline"
                disabled={cleanMutation.isPending}
                onClick={() => { if (cleanMutation.isPending) return; cleanSessionRef.current += 1; setConfirmClean(true); }}
              >
                {t('subscribeRisk.k056')}
              </Button>
            </div>
          </div>
          <DataTable
            columns={eventColumns}
            data={eventsQuery.data?.data ?? []}
            isLoading={eventsQuery.isLoading}
            pagination={{
              page: eventsPage,
              pageSize: 15,
              total: eventsQuery.data?.total ?? 0,
              onPageChange: setEventsPage,
            }}
          />
        </TabsContent>

        <TabsContent value="burns" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
            <div className="w-64">
              <Input
                placeholder={t('subscribeRisk.k083')}
                value={burnsKeyword}
                onChange={(e) => {
                  setBurnsKeyword(e.target.value);
                  setBurnsPage(1);
                }}
              />
            </div>
            <Select
              className="w-32"
              value={burnsStatus}
              onChange={(e) => {
                setBurnsStatus(e.target.value as typeof burnsStatus);
                setBurnsPage(1);
              }}
            >
              <option value="all">{t('subscribeRisk.k084')}</option>
              <option value="pending">{t('subscribeRisk.k016')}</option>
              <option value="rotated">{t('subscribeRisk.k017')}</option>
              <option value="cancelled">{t('subscribeRisk.k018')}</option>
            </Select>
          </div>
          <DataTable
            columns={burnColumns}
            data={burnsQuery.data?.data ?? []}
            isLoading={burnsQuery.isLoading}
            pagination={{
              page: burnsPage,
              pageSize: 15,
              total: burnsQuery.data?.total ?? 0,
              onPageChange: setBurnsPage,
            }}
          />
        </TabsContent>

        <TabsContent value="config" className="mt-5">
          {configQuery.isError ? (
            <div className="xb-surface max-w-3xl space-y-3 rounded-2xl p-5">
              <p className="text-sm text-secondary">{t('subscribeRisk.k024')}</p>
              <Button variant="outline" onClick={() => configQuery.refetch()}>
                {t('subscribeRisk.k025')}
              </Button>
            </div>
          ) : config === null ? (
            <p className="text-sm text-secondary">{t('subscribeRisk.k023')}</p>
          ) : (
            <div className="max-w-4xl space-y-4">
              <p className="xb-hero-stat rounded-[1.25rem] p-6 text-[0.9375rem] leading-relaxed">
                {t('subscribeRisk.k085')}
                <br />
                {t('subscribeRisk.k082')}
              </p>

              {/* ① IP 限制 */}
              <section className="space-y-4 rounded-[1.25rem] border border-border bg-surface p-6 sm:p-7">
                <label className="flex min-h-11 flex-wrap items-center gap-3 text-base font-bold cursor-pointer">
                  <Switch
                    checked={config.ip_limit_enabled}
                    onCheckedChange={(v) => setConfigForm({ ...config, ip_limit_enabled: v })}
                  />
                  {t('subscribeRisk.k032')} — {t('subscribeRisk.k033')}
                </label>
                <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
                  {numField(t('subscribeRisk.k035'), config.max_unique_ips, 1, (v) =>
                    setConfigForm({ ...config, max_unique_ips: v }),
                  )}
                  {numField(t('subscribeRisk.k034'), config.ip_window_seconds, 60, (v) =>
                    setConfigForm({ ...config, ip_window_seconds: v }),
                  )}
                  {numField(t('subscribeRisk.k036'), config.ip_block_seconds, 0, (v) =>
                    setConfigForm({ ...config, ip_block_seconds: v }),
                  )}
                </div>
                <p className="text-sm text-secondary">{t('subscribeRisk.k037')}</p>
                <div>
                  <Label>{t('subscribeRisk.k049')}</Label>
                  <Select
                    className="w-56"
                    value={config.ip_action}
                    onChange={(e) => setConfigForm({ ...config, ip_action: e.target.value })}
                  >
                    {!['deny', 'alert_only'].includes(config.ip_action) && (
                      <option value={config.ip_action}>{config.ip_action}</option>
                    )}
                    <option value="deny">{t('subscribeRisk.k051')}</option>
                    <option value="alert_only">{t('subscribeRisk.k052')}</option>
                  </Select>
                </div>
              </section>

              {/* ② 频率限制 */}
              <section className="space-y-4 rounded-[1.25rem] border border-border bg-surface p-6 sm:p-7">
                <label className="flex min-h-11 flex-wrap items-center gap-3 text-base font-bold cursor-pointer">
                  <Switch
                    checked={config.rate_enabled}
                    onCheckedChange={(v) => setConfigForm({ ...config, rate_enabled: v })}
                  />
                  {t('subscribeRisk.k042')} — {t('subscribeRisk.k043')}
                </label>
                <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
                  {numField(t('subscribeRisk.k045'), config.max_pulls, 1, (v) =>
                    setConfigForm({ ...config, max_pulls: v }),
                  )}
                  {numField(t('subscribeRisk.k044'), config.rate_window_seconds, 60, (v) =>
                    setConfigForm({ ...config, rate_window_seconds: v }),
                  )}
                  {numField(t('subscribeRisk.k046'), config.rate_block_seconds, 0, (v) =>
                    setConfigForm({ ...config, rate_block_seconds: v }),
                  )}
                </div>
                <p className="text-sm text-secondary">{t('subscribeRisk.k047')}</p>
                <div>
                  <Label>{t('subscribeRisk.k049')}</Label>
                  <Select
                    className="w-56"
                    value={config.rate_action}
                    onChange={(e) => setConfigForm({ ...config, rate_action: e.target.value })}
                  >
                    {!['deny', 'alert_only'].includes(config.rate_action) && (
                      <option value={config.rate_action}>{config.rate_action}</option>
                    )}
                    <option value="deny">{t('subscribeRisk.k053')}</option>
                    <option value="alert_only">{t('subscribeRisk.k052')}</option>
                  </Select>
                </div>
              </section>

              {/* ③ UA 黑名单 */}
              <section className="space-y-4 rounded-[1.25rem] border border-border bg-surface p-6 sm:p-7">
                <label className="flex min-h-11 flex-wrap items-center gap-3 text-base font-bold cursor-pointer">
                  <Switch
                    checked={config.ua_blacklist_enabled}
                    onCheckedChange={(v) =>
                      setConfigForm({ ...config, ua_blacklist_enabled: v })
                    }
                  />
                  {t('subscribeRisk.k028')} — {t('subscribeRisk.k029')}
                </label>
                <div>
                  <Label>{t('subscribeRisk.k031')}</Label>
                  <Textarea
                    rows={4}
                    value={config.ua_blacklist}
                    onChange={(e) => setConfigForm({ ...config, ua_blacklist: e.target.value })}
                    placeholder={'BadBot\npython-requests'}
                  />
                  <p className="mt-1 text-sm text-secondary">{t('subscribeRisk.k030')}</p>
                </div>
                <div>
                  <Label>{t('subscribeRisk.k048')}</Label>
                  <Select
                    className="w-56"
                    value={config.ua_action}
                    onChange={(e) => setConfigForm({ ...config, ua_action: e.target.value })}
                  >
                    {!['deny', 'alert_only'].includes(config.ua_action) && (
                      <option value={config.ua_action}>{config.ua_action}</option>
                    )}
                    <option value="deny">{t('subscribeRisk.k051')}</option>
                    <option value="alert_only">{t('subscribeRisk.k052')}</option>
                  </Select>
                </div>
              </section>

              {/* ④ 阅后即焚 */}
              <section className="space-y-4 rounded-[1.25rem] border border-border bg-surface p-6 sm:p-7">
                <label className="flex min-h-11 flex-wrap items-center gap-3 text-base font-bold cursor-pointer">
                  <Switch
                    checked={config.burn_enabled}
                    onCheckedChange={(v) => setConfigForm({ ...config, burn_enabled: v })}
                  />
                  {t('subscribeRisk.k004')} — {t('subscribeRisk.k039')}
                </label>
                <div>
                  <Label>{t('subscribeRisk.k040')}</Label>
                  <Input
                    type="number"
                    min={1}
                    value={config.burn_delay_seconds}
                    onChange={(e) =>
                      setConfigForm({ ...config, burn_delay_seconds: e.target.value })
                    }
                  />
                  <p className="mt-1 text-sm text-secondary">{t('subscribeRisk.k041')}</p>
                </div>
              </section>

              {/* 通用 */}
              <section className="space-y-4 rounded-[1.25rem] border border-border bg-surface p-6 sm:p-7">
                <label className="flex min-h-11 items-center gap-3 text-[0.9375rem] font-semibold cursor-pointer">
                  <Switch
                    checked={config.exclude_admin}
                    onCheckedChange={(v) => setConfigForm({ ...config, exclude_admin: v })}
                  />
                  {t('subscribeRisk.k054')}
                </label>
              </section>

              <div className="sticky bottom-4 flex items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
                <Button
                  type="button"
                  onClick={() => {
                    // Round-26 form6: untouched stored
                    // numerics carry verbatim.
                    const stored = configQuery.data;
                    const carry = (
                      key: 'max_unique_ips' | 'ip_window_seconds' |
                        'ip_block_seconds' | 'max_pulls' |
                        'rate_window_seconds' | 'rate_block_seconds' |
                        'burn_delay_seconds',
                      lo: number,
                      hi: number,
                    ) =>
                      stored && String(config[key]) === String(stored[key])
                        ? stored[key]
                        : strictInt(config[key], lo, hi);
                    const parsed = {
                      max_unique_ips: carry('max_unique_ips', 1, 100),
                      ip_window_seconds: carry('ip_window_seconds', 60, 604800),
                      ip_block_seconds: carry('ip_block_seconds', 0, 2592000),
                      max_pulls: carry('max_pulls', 1, 10000),
                      rate_window_seconds: carry('rate_window_seconds', 60, 2592000),
                      rate_block_seconds: carry('rate_block_seconds', 0, 2592000),
                      burn_delay_seconds: carry('burn_delay_seconds', 1, 2592000),
                    };
                    if (Object.values(parsed).some((v) => v === null)) {
                      toast.error(t('settings.k002'));
                      return;
                    }
                    saveConfigMutation.mutate({
                      ...config,
                      max_unique_ips: parsed.max_unique_ips as number,
                      ip_window_seconds: parsed.ip_window_seconds as number,
                      ip_block_seconds: parsed.ip_block_seconds as number,
                      max_pulls: parsed.max_pulls as number,
                      rate_window_seconds: parsed.rate_window_seconds as number,
                      rate_block_seconds: parsed.rate_block_seconds as number,
                      burn_delay_seconds: parsed.burn_delay_seconds as number,
                    });
                  }}
                  disabled={saveConfigMutation.isPending}
                >
                  {t('themes.k004')}
                </Button>
                {configForm !== null && (
                  <Button type="button" variant="ghost" onClick={() => setConfigForm(null)}>
                    {t('subscribeRisk.k055')}
                  </Button>
                )}
              </div>
            </div>
          )}
        </TabsContent>
      </Tabs>

      {/* 详情抽屉 */}
      <Dialog
        open={detailEvent !== null}
        onOpenChange={(open) => {
          if (!open) setDetailEvent(null);
        }}
      >
        <DrawerContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>{t('subscribeRisk.k022')}</DialogTitle>
            <DialogDescription>
              {detailEvent?.email ?? '—'}（#{detailEvent?.user_id}）
            </DialogDescription>
          </DialogHeader>
          {detailEvent !== null && (
            <div className="mt-5">
              <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-6 gap-y-3 text-[0.9375rem]">
                <dt className="text-secondary">{t('common.time')}</dt>
                <dd>{formatDateTime(detailEvent.created_at)}</dd>
                <dt className="text-secondary">IP</dt>
                <dd className="font-mono">{detailEvent.ip ?? '—'}</dd>
                <dt className="text-secondary">{t('subscribeGuard.k010')}</dt>
                <dd>{detailEvent.ip_region ?? t('common.unknown')}</dd>
                <dt className="text-secondary">{t('subscribeRisk.k069')}</dt>
                <dd>{decisionLabel(detailEvent.decision)}</dd>
                <dt className="text-secondary">{t('subscribeRisk.k021')}</dt>
                <dd>{reasonLabel(detailEvent.reason)}</dd>
                <dt className="text-secondary">{t('subscribeRisk.k070')}</dt>
                <dd>{detailEvent.response_status ?? '—'}</dd>
                <dt className="text-secondary">{t('subscribeRisk.k071')}</dt>
                <dd>
                  {detailEvent.blocked_until
                    ? formatDateTime(detailEvent.blocked_until)
                    : '—'}
                </dd>
                <dt className="col-span-2 text-secondary">{t('subscribeGuard.k061')}</dt>
                <dd className="col-span-2 break-all font-mono text-secondary">
                  {detailEvent.user_agent ?? '—'}
                </dd>
              </dl>
            </div>
          )}
        </DrawerContent>
      </Dialog>

      {/* 清理事件确认 */}
      <Dialog open={confirmClean} onOpenChange={(o) => { if (!o && cleanMutation.isPending) return; if (!o) cleanSessionRef.current += 1; setConfirmClean(o); }}>
        <DrawerContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('subscribeRisk.k057')}</DialogTitle>
            <DialogDescription>
              {t('subscribeRisk.k058', { v0: strictInt(cleanDays, 0, 36500) ?? '—' })}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 flex justify-end gap-2">
            <Button type="button" variant="ghost" disabled={cleanMutation.isPending} onClick={() => { if (!cleanMutation.isPending) { cleanSessionRef.current += 1; setConfirmClean(false); } }}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={cleanMutation.isPending || strictInt(cleanDays, 0, 36500) === null}
              onClick={() => {
                const days = strictInt(cleanDays, 0, 36500);
                if (days !== null) cleanMutation.mutate({ days, session: cleanSessionRef.current });
              }}
            >
              {t('subscribeRisk.k059')}
            </Button>
          </div>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
