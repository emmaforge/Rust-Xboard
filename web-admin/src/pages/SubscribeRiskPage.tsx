import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Ban, Flame, ShieldAlert, ShieldCheck } from 'lucide-react';
import { useMemo, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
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
  return Math.floor(new Date(`${date}T00:00:00`).getTime() / 1000);
}

function dateToEndTs(date: string): number | undefined {
  if (!date) return undefined;
  return Math.floor(new Date(`${date}T23:59:59`).getTime() / 1000);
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

  const [configForm, setConfigForm] = useState<Schemas['SubscribeRiskConfigDto'] | null>(null);
  const config = configForm ?? configQuery.data ?? null;

  const cleanMutation = useMutation({
    mutationFn: async (days: number) => {
      const endAt = Math.floor(Date.now() / 1000) - days * 86400;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-risk/clean-events', {
          params: { path: adminPathParams() },
          body: { start_at: 0, end_at: endAt },
        }),
      );
    },
    onSuccess: (data) => {
      const deleted = (data as unknown as { deleted?: number } | null)?.deleted ?? 0;
      toast.success(t('subscribeRisk.k060', { v0: deleted }));
      setConfirmClean(false);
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
    onSuccess: () => {
      toast.success(t('subscribeRisk.k026'));
      setConfigForm(null);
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
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-xs font-medium">
            {row.original.email ?? '—'}
            <span className="ml-1 text-muted">#{row.original.user_id}</span>
          </span>
        ),
      },
      {
        accessorKey: 'ip',
        header: 'IP',
        cell: ({ row }) => (
          <span className="font-mono text-xs text-secondary">{row.original.ip ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'ip_region',
        header: t('subscribeGuard.k010'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{row.original.ip_region ?? t('common.unknown')}</span>
        ),
      },
      {
        accessorKey: 'decision',
        header: t('subscribeRisk.k069'),
        cell: ({ row }) => (
          <span
            className={
              row.original.decision === 'deny'
                ? 'rounded bg-danger/10 px-2 py-0.5 text-xs font-medium text-danger'
                : row.original.decision === 'failed'
                  ? 'rounded bg-amber-500/10 px-2 py-0.5 text-xs font-medium text-amber-600 dark:text-amber-400'
                  : 'rounded bg-emerald-500/10 px-2 py-0.5 text-xs font-medium text-emerald-600 dark:text-emerald-400'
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
          <span className="text-xs text-secondary">{reasonLabel(row.original.reason)}</span>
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
              size="sm"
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
          <span className="text-xs font-medium">
            {row.original.email ?? '—'}
            <span className="ml-1 text-muted">#{row.original.user_id}</span>
          </span>
        ),
      },
      {
        accessorKey: 'first_success_at',
        header: t('subscribeRisk.k072'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">
            {formatDateTime(row.original.first_success_at)}
          </span>
        ),
      },
      {
        accessorKey: 'expires_at',
        header: t('subscribeRisk.k073'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">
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
                ? 'rounded bg-amber-500/10 px-2 py-0.5 text-xs font-medium text-amber-600 dark:text-amber-400'
                : row.original.status === 'rotated'
                  ? 'rounded bg-emerald-500/10 px-2 py-0.5 text-xs font-medium text-emerald-600 dark:text-emerald-400'
                  : 'rounded bg-danger/10 px-2 py-0.5 text-xs font-medium text-danger'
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
          <span className="text-xs text-secondary">
            {row.original.rotated_at ? formatDateTime(row.original.rotated_at) : '—'}
          </span>
        ),
      },
      {
        accessorKey: 'cancelled_at',
        header: t('subscribeRisk.k075'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">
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
                size="sm"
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
    value: number,
    min: number,
    onChange: (v: number) => void,
  ) => (
    <div>
      <Label>{label}</Label>
      <Input
        type="number"
        min={min}
        value={value}
        onChange={(e) => onChange(Number(e.target.value) || min)}
      />
    </div>
  );

  return (
    <div className="space-y-5">
      <div>
        <h1 className="flex items-center gap-2 text-xl font-semibold text-foreground">
          <ShieldAlert className="h-5 w-5 text-brand" />
          {t('shell.k020')}
        </h1>
        <p className="mt-1 text-xs text-secondary">{t('subscribeRisk.k062')}</p>
      </div>

      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-4">
        {statCards.map((card) => (
          <div key={card.label} className="xb-surface rounded-2xl p-5">
            <div className="flex items-center justify-between text-xs font-medium text-secondary">
              <span>{card.label}</span>
              <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-brand-soft text-brand">
                <card.icon className="h-4 w-4" />
              </div>
            </div>
            <div className="mt-3 text-2xl font-bold text-foreground tabular-nums">
              {card.value}
            </div>
            <p className="mt-2.5 text-xs text-muted">{card.hint}</p>
          </div>
        ))}
      </div>

      <Tabs value={tab} onValueChange={(v) => setTab(v as typeof tab)}>
        <TabsList>
          <TabsTrigger value="events">{t('subscribeRisk.k005')}</TabsTrigger>
          <TabsTrigger value="burns">{t('subscribeRisk.k015')}</TabsTrigger>
          <TabsTrigger value="config">{t('subscribeRisk.k006')}</TabsTrigger>
        </TabsList>

        <TabsContent value="events" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3">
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
            <span className="text-xs text-muted">{t('subscribeRisk.k063')}</span>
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
                size="sm"
                onClick={() => setConfirmClean(true)}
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
          <div className="flex flex-wrap items-center gap-3">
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
            <p className="text-xs text-muted">{t('subscribeRisk.k023')}</p>
          ) : (
            <div className="xb-surface max-w-3xl space-y-6 rounded-2xl p-5">
              <p className="text-xs text-muted">
                {t('subscribeRisk.k085')}
                <br />
                {t('subscribeRisk.k082')}
              </p>

              {/* ① IP 限制 */}
              <section className="space-y-3 border-t border-border pt-5">
                <label className="flex items-center gap-2 text-sm font-medium">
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
                <p className="text-xs text-muted">{t('subscribeRisk.k037')}</p>
                <div>
                  <Label>{t('subscribeRisk.k049')}</Label>
                  <Select
                    className="w-56"
                    value={config.ip_action}
                    onChange={(e) => setConfigForm({ ...config, ip_action: e.target.value })}
                  >
                    <option value="deny">{t('subscribeRisk.k051')}</option>
                    <option value="alert_only">{t('subscribeRisk.k052')}</option>
                  </Select>
                </div>
              </section>

              {/* ② 频率限制 */}
              <section className="space-y-3 border-t border-border pt-5">
                <label className="flex items-center gap-2 text-sm font-medium">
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
                <p className="text-xs text-muted">{t('subscribeRisk.k047')}</p>
                <div>
                  <Label>{t('subscribeRisk.k049')}</Label>
                  <Select
                    className="w-56"
                    value={config.rate_action}
                    onChange={(e) => setConfigForm({ ...config, rate_action: e.target.value })}
                  >
                    <option value="deny">{t('subscribeRisk.k053')}</option>
                    <option value="alert_only">{t('subscribeRisk.k052')}</option>
                  </Select>
                </div>
              </section>

              {/* ③ UA 黑名单 */}
              <section className="space-y-3 border-t border-border pt-5">
                <label className="flex items-center gap-2 text-sm font-medium">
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
                  <p className="mt-1 text-xs text-muted">{t('subscribeRisk.k030')}</p>
                </div>
                <div>
                  <Label>{t('subscribeRisk.k048')}</Label>
                  <Select
                    className="w-56"
                    value={config.ua_action}
                    onChange={(e) => setConfigForm({ ...config, ua_action: e.target.value })}
                  >
                    <option value="deny">{t('subscribeRisk.k051')}</option>
                    <option value="alert_only">{t('subscribeRisk.k052')}</option>
                  </Select>
                </div>
              </section>

              {/* ④ 阅后即焚 */}
              <section className="space-y-3 border-t border-border pt-5">
                <label className="flex items-center gap-2 text-sm font-medium">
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
                      setConfigForm({ ...config, burn_delay_seconds: Number(e.target.value) || 1 })
                    }
                  />
                  <p className="mt-1 text-xs text-muted">{t('subscribeRisk.k041')}</p>
                </div>
              </section>

              {/* 通用 */}
              <section className="space-y-3 border-t border-border pt-5">
                <label className="flex items-center gap-2 text-xs">
                  <Switch
                    checked={config.exclude_admin}
                    onCheckedChange={(v) => setConfigForm({ ...config, exclude_admin: v })}
                  />
                  {t('subscribeRisk.k054')}
                </label>
              </section>

              <div className="flex items-center gap-3">
                <Button
                  type="button"
                  onClick={() => saveConfigMutation.mutate(config)}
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
              <dl className="grid grid-cols-2 gap-x-4 gap-y-2 text-xs">
                <dt className="text-muted">{t('common.time')}</dt>
                <dd>{formatDateTime(detailEvent.created_at)}</dd>
                <dt className="text-muted">IP</dt>
                <dd className="font-mono">{detailEvent.ip ?? '—'}</dd>
                <dt className="text-muted">{t('subscribeGuard.k010')}</dt>
                <dd>{detailEvent.ip_region ?? t('common.unknown')}</dd>
                <dt className="text-muted">{t('subscribeRisk.k069')}</dt>
                <dd>{decisionLabel(detailEvent.decision)}</dd>
                <dt className="text-muted">{t('subscribeRisk.k021')}</dt>
                <dd>{reasonLabel(detailEvent.reason)}</dd>
                <dt className="text-muted">{t('subscribeRisk.k070')}</dt>
                <dd>{detailEvent.response_status ?? '—'}</dd>
                <dt className="text-muted">{t('subscribeRisk.k071')}</dt>
                <dd>
                  {detailEvent.blocked_until
                    ? formatDateTime(detailEvent.blocked_until)
                    : '—'}
                </dd>
                <dt className="col-span-2 text-muted">{t('subscribeGuard.k061')}</dt>
                <dd className="col-span-2 break-all font-mono text-secondary">
                  {detailEvent.user_agent ?? '—'}
                </dd>
              </dl>
            </div>
          )}
        </DrawerContent>
      </Dialog>

      {/* 清理事件确认 */}
      <Dialog open={confirmClean} onOpenChange={setConfirmClean}>
        <DrawerContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('subscribeRisk.k057')}</DialogTitle>
            <DialogDescription>
              {t('subscribeRisk.k058', { v0: cleanDays || '30' })}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 flex justify-end gap-2">
            <Button type="button" variant="ghost" onClick={() => setConfirmClean(false)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={cleanMutation.isPending}
              onClick={() => cleanMutation.mutate(Number(cleanDays) || 30)}
            >
              {t('subscribeRisk.k059')}
            </Button>
          </div>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
