import { useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertTriangle, Ban, Download, Globe, ShieldAlert, Users } from 'lucide-react';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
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
import { useT } from '@/i18n';
import { LoadError } from '@/components/LoadError';
import { dateInputStartToUnix, dateInputToUnix } from '@/lib/dates';
import { useExclusiveMutation } from '@/lib/use-exclusive-mutation';

type LogRow = Schemas['SubscribeLogItemDto'];
type AbuseRow = Schemas['SubscribeAbuseItemDto'];
type UserStatRow = Schemas['SubscribeUserStatDto'];
// C15-P2-6 (`round15_config_numeric_strict`): numeric fields keep
// raw text while typing; strict conversion at save/clean.
type GuardForm = Omit<
  Schemas['SubscribeGuardConfigDto'],
  'max_unique_ips' | 'time_window_hours' | 'rate_limit_seconds' | 'log_retention_days'
> & {
  max_unique_ips: number | string;
  time_window_hours: number | string;
  rate_limit_seconds: number | string;
  log_retention_days: number | string;
};
function strictInt(raw: number | string, lo: number, hi: number): number | null {
  const text = String(raw).trim();
  if (!/^\d+$/.test(text)) return null;
  const n = Number(text);
  return n >= lo && n <= hi ? n : null;
}

type GuardRow = LogRow | AbuseRow | UserStatRow;
type BanTarget = { user_id: number; email: string; unban: boolean };
const guardConfigKey = ['admin', 'subscribe-guard', 'config'] as const;

function GuardTable<T extends GuardRow>({ query, columns, page, onPageChange }: {
  query: {
    data?: { total: number; data: T[] };
    isError: boolean;
    isLoading: boolean;
    isFetching: boolean;
    refetch: () => Promise<unknown>;
  };
  columns: ColumnDef<T>[];
  page: number;
  onPageChange: (next: number) => void;
}) {
  if (query.isError) return <LoadError query={query} />;
  return (
    <DataTable
      columns={columns}
      data={query.data?.data ?? []}
      isLoading={query.isLoading}
      pagination={{ page, pageSize: 15, total: query.data?.total ?? 0, onPageChange }}
    />
  );
}

/** `{ip, region, count}` entries stored in an abuse row's `ip_list` JSON. */
function abuseIpList(value: unknown): { ip: string; region?: string | null; count: number }[] {
  if (!Array.isArray(value)) return [];
  return value
    .filter((v): v is Record<string, unknown> => typeof v === 'object' && v !== null)
    .map((v) => ({
      ip: typeof v.ip === 'string' ? v.ip : '—',
      region: typeof v.region === 'string' ? v.region : null,
      count: typeof v.count === 'number' ? v.count : 0,
    }));
}

function actionLabel(action: string, t: ReturnType<typeof useT>): string {
  switch (action) {
    case 'auto_ban':
      return t('subscribeGuard.k001');
    case 'reset_only':
      return t('subscribeGuard.k002');
    case 'alert_only':
      return t('subscribeGuard.k003');
    default:
      return action || '—';
  }
}

export function SubscribeGuardPage() {
  const t = useT();
  const toast = useToast();
  const queryClient = useQueryClient();
  const [tab, setTab] = useState<'logs' | 'users' | 'abuse' | 'config'>('logs');

  // --- 拉取日志 filters ---
  const [logsPage, setLogsPage] = useState(1);
  const [logsKeyword, setLogsKeyword] = useState('');
  const [logsSuccess, setLogsSuccess] = useState<'all' | 'success' | 'failure'>('all');
  const [logsStart, setLogsStart] = useState('');
  const [logsEnd, setLogsEnd] = useState('');

  // --- 可疑用户 filters ---
  const [statsHours, setStatsHours] = useState(24);
  const [statsMinIps, setStatsMinIps] = useState(2);
  const [statsPage, setStatsPage] = useState(1);

  // --- 封禁记录 filters ---
  const [abusePage, setAbusePage] = useState(1);
  const [abuseKeyword, setAbuseKeyword] = useState('');

  // --- 详情抽屉 / 确认框 ---
  const [detailLog, setDetailLog] = useState<LogRow | null>(null);
  const [detailUser, setDetailUser] = useState<UserStatRow | AbuseRow | null>(null);
  const [target, setTarget] = useState<BanTarget | null>(null);
  const [cleanDays, setCleanDays] = useState('30');
  const [confirmClean, setConfirmClean] = useState(false);
  // C16-P2-4 (`round16_dialog_session`)
  const cleanSessionRef = useRef(0);

  const validDays = strictInt(cleanDays, 1, 36500);
  const invalidateGuard = () =>
    queryClient.invalidateQueries({ queryKey: ['admin', 'subscribe-guard'] });

  const dashboardQuery = useQuery({
    queryKey: ['admin', 'subscribe-guard', 'dashboard'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/dashboard', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const logsQuery = useQuery({
    queryKey: [
      'admin',
      'subscribe-guard',
      'logs',
      logsPage,
      logsKeyword.trim(),
      logsSuccess,
      logsStart,
      logsEnd,
    ],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/logs', {
          params: {
            path: adminPathParams(),
            query: {
              current: logsPage,
              page_size: 15,
              keyword: logsKeyword.trim() || undefined,
              success: logsSuccess === 'all' ? undefined : logsSuccess === 'success',
              start_ts: dateInputStartToUnix(logsStart) ?? undefined,
              end_ts: dateInputToUnix(logsEnd) ?? undefined,
            },
          },
        }),
      ),
  });

  const statsQuery = useQuery({
    queryKey: ['admin', 'subscribe-guard', 'user-stats', statsHours, statsMinIps, statsPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/user-stats', {
          params: {
            path: adminPathParams(),
            query: { hours: statsHours, min_ips: statsMinIps, current: statsPage, page_size: 15 },
          },
        }),
      ),
  });

  const abuseQuery = useQuery({
    queryKey: ['admin', 'subscribe-guard', 'abuse', abusePage, abuseKeyword.trim()],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/abuse', {
          params: {
            path: adminPathParams(),
            query: { current: abusePage, page_size: 15, keyword: abuseKeyword.trim() || undefined },
          },
        }),
      ),
  });

  const detailUserId = detailUser?.user_id ?? detailLog?.user_id ?? null;
  const detailQuery = useQuery({
    queryKey: ['admin', 'subscribe-guard', 'user-ip-detail', detailUserId, statsHours],
    enabled: detailUserId !== null && (detailLog !== null || detailUser !== null),
    queryFn: async () => {
      const data = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/user-ip-detail', {
          params: {
            path: adminPathParams(),
            query: { user_id: detailUserId!, hours: statsHours },
          },
        }),
      );
      if (data.user_id !== detailUserId) throw new Error('Unexpected subscription detail user');
      return data;
    },
  });

  const configQuery = useQuery({
    queryKey: guardConfigKey,
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/config', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const [configForm, setConfigForm] = useState<GuardForm | null>(null);
  const [configReadbackFailed, setConfigReadbackFailed] = useState(false);
  const config = configForm ?? configQuery.data ?? null;
  useEffect(() => {
    if (configQuery.isSuccess) setConfigReadbackFailed(false);
  }, [configQuery.isSuccess]);

  const ban = useExclusiveMutation(
    async ({ user_id, unban }: BanTarget) => {
      const endpoint = unban
        ? '/api/v2/{secure_path}/system/subscribe-guard/unban'
        : '/api/v2/{secure_path}/system/subscribe-guard/ban';
      const result = unwrapEnvelope(await apiClient.POST(endpoint, {
        params: { path: adminPathParams() },
        body: { user_id },
      }));
      if (result !== true) throw new Error('Missing status confirmation');
    },
    async (_, submitted) => {
      toast.success(t(submitted.unban ? 'subscribeGuard.k006' : 'subscribeGuard.k004'));
      setTarget(cur => cur === submitted ? null : cur);
      setDetailLog(cur => cur?.user_id === submitted.user_id ? null : cur);
      setDetailUser(cur => cur?.user_id === submitted.user_id ? null : cur);
      await Promise.all([
        invalidateGuard(),
        queryClient.invalidateQueries({ queryKey: ['admin', 'users'] }),
      ]);
    },
    ({ unban }) => t(unban ? 'subscribeGuard.k007' : 'subscribeGuard.k005'),
  );

  const cleanMutation = useExclusiveMutation(
    async ({ days }: { days: number; session: number }) => {
      const result = unwrapEnvelope(await apiClient.POST('/api/v2/{secure_path}/system/subscribe-guard/clean-logs', {
        params: { path: adminPathParams() },
        body: { days },
      }));
      const { deleted } = result as { deleted?: unknown };
      if (typeof deleted !== 'number' || !Number.isSafeInteger(deleted) || deleted < 0) {
        throw new Error('Invalid cleanup count');
      }
      return deleted;
    },
    (deleted, { session }) => {
      toast.success(t('subscribeGuard.k084', { v0: deleted }));
      if (cleanSessionRef.current === session) setConfirmClean(false);
      return invalidateGuard();
    },
    () => t('subscribeGuard.k008'),
  );

  const saveConfigMutation = useExclusiveMutation(
    async ({ body }: { body: Schemas['SubscribeGuardConfigDto']; draft: GuardForm | null }) => {
      const result = unwrapEnvelope(await apiClient.POST('/api/v2/{secure_path}/system/subscribe-guard/config', {
        params: { path: adminPathParams() },
        body,
      }));
      if (result !== true) throw new Error('Missing settings confirmation');
    },
    async (_, { body, draft }) => {
      await queryClient.cancelQueries({ queryKey: guardConfigKey, exact: true });
      // A confirmed write provides the fallback while reading the authoritative settings.
      queryClient.setQueryData(guardConfigKey, body);
      setConfigForm(cur => cur === draft ? null : cur);
      await invalidateGuard();
      if (queryClient.getQueryState(guardConfigKey)?.status === 'success') {
        toast.success(t('subscribeGuard.k009'));
      } else {
        setConfigReadbackFailed(true);
        toast.warning(t('subscribeGuard.readbackFailed'));
      }
    },
    () => t('settings.k002'),
  );

  const banPending = ban.isPending;
  const banButton = useCallback((row: GuardRow, inDrawer = false) => {
    const { user_id, email, user_banned: unban } = row;
    if (!email || typeof user_id !== 'number' || !Number.isSafeInteger(user_id) || user_id < 1) return null;
    return (
      <Button
        type="button"
        variant={inDrawer ? (unban ? 'outline' : 'danger') : 'ghost'}
        size="sm"
        className={unban ? 'text-success hover:text-success' : inDrawer ? undefined : 'text-danger hover:text-danger'}
        disabled={banPending}
        onClick={e => {
          e.stopPropagation();
          if (!banPending) setTarget({ user_id, email, unban });
        }}
      >
        {t(unban ? 'subscribeGuard.k070' : 'subscribeGuard.k071')}
      </Button>
    );
  }, [banPending, t]);

  const rowActions = useCallback((row: GuardRow) => (
    <div className="flex items-center gap-1">
      <Button type="button" variant="ghost" size="sm" onClick={e => {
        e.stopPropagation();
        setDetailLog('ip' in row ? row : null);
        setDetailUser('ip' in row ? null : row);
      }}>
        {t('subscribeGuard.k081')}
      </Button>
      {banButton(row)}
    </div>
  ), [banButton, t]);

  const logColumns = useMemo<ColumnDef<LogRow>[]>(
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
            {row.original.user_id === null && (
              <span className="ml-1 text-muted">{t('loginLogs.k003')}</span>
            )}
          </span>
        ),
      },
      {
        accessorKey: 'ip',
        header: 'IP',
        cell: ({ row }) => (
          <span className="font-mono text-xs text-secondary">{row.original.ip}</span>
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
        accessorKey: 'client',
        header: t('subscribeGuard.k011'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{row.original.client}</span>
        ),
      },
      {
        id: 'result',
        header: t('loginLogs.k006'),
        cell: ({ row }) =>
          row.original.success ? (
            <span className="rounded bg-emerald-500/10 px-2 py-0.5 text-xs font-medium text-emerald-600 dark:text-emerald-400">
              {t('subscribeGuard.k058')}
            </span>
          ) : (
            <span className="rounded bg-danger/10 px-2 py-0.5 text-xs font-medium text-danger">
              {t('updates.k007')}
            </span>
          ),
      },
      {
        accessorKey: 'failure_reason',
        header: t('loginLogs.k007'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{row.original.failure_reason ?? '—'}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => rowActions(row.original),
      },
    ],
    [rowActions, t],
  );

  const statsColumns = useMemo<ColumnDef<UserStatRow>[]>(
    () => [
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-xs font-medium">{row.original.email ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'unique_ips',
        header: t('subscribeGuard.k012'),
        cell: ({ row }) => (
          <span
            className={
              row.original.unique_ips >= 5
                ? 'text-xs font-semibold text-danger'
                : 'text-sm font-medium text-foreground'
            }
          >
            {row.original.unique_ips}
          </span>
        ),
      },
      {
        accessorKey: 'total_pulls',
        header: t('subscribeGuard.k013'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{row.original.total_pulls}</span>
        ),
      },
      {
        accessorKey: 'last_pull',
        header: t('subscribeGuard.k014'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.last_pull)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => rowActions(row.original),
      },
    ],
    [rowActions, t],
  );

  const abuseColumns = useMemo<ColumnDef<AbuseRow>[]>(
    () => [
      {
        accessorKey: 'created_at',
        header: t('subscribeGuard.k015'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-xs font-medium">{row.original.email ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'unique_ip_count',
        header: t('subscribeGuard.k012'),
        cell: ({ row }) => (
          <span className="text-xs font-semibold text-danger">{row.original.unique_ip_count}</span>
        ),
      },
      {
        accessorKey: 'action_taken',
        header: t('subscribeGuard.k016'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{actionLabel(row.original.action_taken, t)}</span>
        ),
      },
      {
        accessorKey: 'ip_list',
        header: t('subscribeGuard.k017'),
        cell: ({ row }) => {
          const ips = abuseIpList(row.original.ip_list);
          return (
            <span className="font-mono text-xs text-secondary">
              {ips
                .slice(0, 3)
                .map((i) => i.ip)
                .join('、')}
              {ips.length > 3 ? t('subscribeGuard.k083', { v0: ips.length }) : ''}
            </span>
          );
        },
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => rowActions(row.original),
      },
    ],
    [rowActions, t],
  );

  const d = dashboardQuery.isError ? undefined : dashboardQuery.data;
  const statCards = [
    { label: t('subscribeGuard.k018'), value: d?.today_pulls ?? '—', icon: Download, hint: t('subscribeGuard.k019') },
    { label: t('subscribeGuard.k020'), value: d?.today_users ?? '—', icon: Users, hint: t('subscribeGuard.k021') },
    {
      label: t('subscribeGuard.k022'),
      value: d?.suspicious_users ?? '—',
      icon: AlertTriangle,
      hint: t('subscribeGuard.k023'),
    },
    { label: t('subscribeGuard.k024'), value: d?.total_abuse ?? '—', icon: Ban, hint: t('subscribeGuard.k025') },
    { label: t('subscribeGuard.k026'), value: d?.total_logs ?? '—', icon: Globe, hint: t('subscribeGuard.k027') },
  ];

  return (
    <div className="space-y-5">
      <div>
        <h1 className="flex items-center gap-2 text-xl font-semibold text-foreground">
          <ShieldAlert className="h-5 w-5 text-brand" />
          {t('shell.k015')}
        </h1>
        <p className="mt-1 text-xs text-secondary">
          {t('subscribeGuard.k080')}
        </p>
      </div>

      {dashboardQuery.isError && <LoadError query={dashboardQuery} />}

      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-5">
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
          <TabsTrigger value="logs">{t('subscribeGuard.k028')}</TabsTrigger>
          <TabsTrigger value="users">{t('subscribeGuard.k029')}</TabsTrigger>
          <TabsTrigger value="abuse">{t('subscribeGuard.k030')}</TabsTrigger>
          <TabsTrigger value="config">{t('plugins.k015')}</TabsTrigger>
        </TabsList>

        <TabsContent value="logs" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3">
            <div className="w-64">
              <Input
                placeholder={t('subscribeGuard.k031')}
                value={logsKeyword}
                onChange={(e) => {
                  setLogsKeyword(e.target.value);
                  setLogsPage(1);
                }}
              />
            </div>
            <Select
              className="w-32"
              value={logsSuccess}
              onChange={(e) => {
                setLogsSuccess(e.target.value as 'all' | 'success' | 'failure');
                setLogsPage(1);
              }}
            >
              <option value="all">{t('loginLogs.k010')}</option>
              <option value="success">{t('loginLogs.k011')}</option>
              <option value="failure">{t('loginLogs.k012')}</option>
            </Select>
            <Input
              type="date"
              className="w-40"
              value={logsStart}
              onChange={(e) => {
                setLogsStart(e.target.value);
                setLogsPage(1);
              }}
            />
            <span className="text-xs text-muted">{t('subscribeGuard.k032')}</span>
            <Input
              type="date"
              className="w-40"
              value={logsEnd}
              onChange={(e) => {
                setLogsEnd(e.target.value);
                setLogsPage(1);
              }}
            />
            <div className="ml-auto flex items-center gap-2">
              <Input
                className="w-24"
                value={cleanDays}
                inputMode="numeric"
                aria-invalid={validDays === null}
                onChange={(e) => setCleanDays(e.target.value)}
                placeholder={t('subscribeGuard.k033')}
              />
              {validDays === null && <span role="alert" className="text-xs text-danger">1–36500</span>}
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={cleanMutation.isPending || validDays === null}
                onClick={() => {
                  if (cleanMutation.isPending || validDays === null) return;
                  cleanSessionRef.current += 1;
                  setConfirmClean(true);
                }}
              >
                {t('subscribeGuard.k079')}
              </Button>
            </div>
          </div>
          <GuardTable query={logsQuery} columns={logColumns} page={logsPage} onPageChange={setLogsPage} />
        </TabsContent>

        <TabsContent value="users" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3">
            <Select
              className="w-36"
              value={String(statsHours)}
              onChange={(e) => {
                setStatsHours(Number(e.target.value));
                setStatsPage(1);
              }}
            >
              <option value="24">{t('subscribeGuard.k034')}</option>
              <option value="72">{t('subscribeGuard.k035')}</option>
              <option value="168">{t('subscribeGuard.k036')}</option>
            </Select>
            <Select
              className="w-40"
              value={String(statsMinIps)}
              onChange={(e) => {
                setStatsMinIps(Number(e.target.value));
                setStatsPage(1);
              }}
            >
              <option value="2">{t('subscribeGuard.k037')}</option>
              <option value="3">{t('subscribeGuard.k038')}</option>
              <option value="5">{t('subscribeGuard.k039')}</option>
            </Select>
            <p className="text-xs text-muted">{t('subscribeGuard.k040')}</p>
          </div>
          <GuardTable query={statsQuery} columns={statsColumns} page={statsPage} onPageChange={setStatsPage} />
        </TabsContent>

        <TabsContent value="abuse" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3">
            <div className="w-64">
              <Input
                placeholder={t('subscribeGuard.k041')}
                value={abuseKeyword}
                onChange={(e) => {
                  setAbuseKeyword(e.target.value);
                  setAbusePage(1);
                }}
              />
            </div>
          </div>
          <GuardTable query={abuseQuery} columns={abuseColumns} page={abusePage} onPageChange={setAbusePage} />
        </TabsContent>

        <TabsContent value="config" className="mt-5">
          {configQuery.isError && (
            <div role="alert" className="xb-surface mb-4 flex max-w-3xl flex-wrap items-center justify-between gap-3 rounded-2xl p-5">
              <p className="text-sm text-secondary">{t(configReadbackFailed ? 'subscribeGuard.readbackFailed' : 'subscribeGuard.k085')}</p>
              <Button type="button" variant="outline" disabled={configQuery.isFetching} onClick={() => void configQuery.refetch()}>
                {t('subscribeGuard.k086')}
              </Button>
            </div>
          )}
          {config === null ? (
            !configQuery.isError && <p className="text-xs text-muted">{t('subscribeGuard.k042')}</p>
          ) : (
            <div className="xb-surface max-w-3xl space-y-4 rounded-2xl p-5">
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <Label>{t('subscribeGuard.k043')}</Label>
                  <Input
                    type="number"
                    min={1}
                    value={config.max_unique_ips}
                    onChange={(e) =>
                      setConfigForm({ ...config, max_unique_ips: e.target.value })
                    }
                  />
                  <p className="mt-1 text-xs text-muted">{t('subscribeGuard.k044')}</p>
                </div>
                <div>
                  <Label>{t('subscribeGuard.k045')}</Label>
                  <Input
                    type="number"
                    min={1}
                    value={config.time_window_hours}
                    onChange={(e) =>
                      setConfigForm({ ...config, time_window_hours: e.target.value })
                    }
                  />
                </div>
                <div>
                  <Label>{t('subscribeGuard.k046')}</Label>
                  <Select
                    value={config.action_mode}
                    onChange={(e) =>
                      setConfigForm({ ...config, action_mode: e.target.value })
                    }
                  >
                    {!['auto_ban', 'reset_only', 'alert_only'].includes(
                      config.action_mode,
                    ) && (
                      <option value={config.action_mode}>
                        {config.action_mode}
                      </option>
                    )}
                    <option value="auto_ban">{t('subscribeGuard.k047')}</option>
                    <option value="reset_only">{t('subscribeGuard.k048')}</option>
                    <option value="alert_only">{t('subscribeGuard.k049')}</option>
                  </Select>
                </div>
                <div>
                  <Label>{t('subscribeGuard.k050')}</Label>
                  <Input
                    type="number"
                    min={0}
                    value={config.rate_limit_seconds}
                    onChange={(e) =>
                      setConfigForm({ ...config, rate_limit_seconds: e.target.value })
                    }
                  />
                  <p className="mt-1 text-xs text-muted">{t('subscribeGuard.k051')}</p>
                </div>
                <div>
                  <Label>{t('subscribeGuard.k052')}</Label>
                  <Input
                    type="number"
                    min={0}
                    value={config.log_retention_days}
                    onChange={(e) =>
                      setConfigForm({ ...config, log_retention_days: e.target.value })
                    }
                  />
                  <p className="mt-1 text-xs text-muted">{t('subscribeGuard.k053')}</p>
                </div>
                <div>
                  <Label>{t('subscribeGuard.k054')}</Label>
                  <Input
                    value={config.ban_reason}
                    onChange={(e) => setConfigForm({ ...config, ban_reason: e.target.value })}
                  />
                </div>
              </div>
              <div>
                <Label>{t('subscribeGuard.k055')}</Label>
                <Textarea
                  rows={4}
                  value={config.ip_whitelist}
                  onChange={(e) => setConfigForm({ ...config, ip_whitelist: e.target.value })}
                  placeholder={'203.0.113.9\n198.51.100.0/24'}
                />
                <p className="mt-1 text-xs text-muted">{t('subscribeGuard.k056')}</p>
              </div>
              <div className="flex flex-wrap items-center gap-6">
                <label className="flex items-center gap-2 text-xs">
                  <Switch
                    checked={config.enable_subnet_grouping}
                    onCheckedChange={(v) =>
                      setConfigForm({ ...config, enable_subnet_grouping: v })
                    }
                  />
                  {t('subscribeGuard.k078')}
                </label>
                <label className="flex items-center gap-2 text-xs">
                  <Switch
                    checked={config.enable_telegram_notify}
                    onCheckedChange={(v) =>
                      setConfigForm({ ...config, enable_telegram_notify: v })
                    }
                  />
                  {t('subscribeGuard.k077')}
                </label>
                <label className="flex items-center gap-2 text-xs">
                  <Switch
                    checked={config.exclude_admin}
                    onCheckedChange={(v) => setConfigForm({ ...config, exclude_admin: v })}
                  />
                  {t('subscribeGuard.k076')}
                </label>
              </div>
              <div className="flex items-center gap-3">
                <Button
                  type="button"
                  onClick={() => {
                    // Round-26 C26-P2-1 form6 + round-27 ranges aligned to backend: untouched
                    // stored numerics carry verbatim; only
                    // edited fields are strict-validated, so
                    // an out-of-range stored value cannot
                    // block an adjacent toggle save.
                    const stored = configQuery.data;
                    const carry = (
                      key: 'max_unique_ips' | 'time_window_hours' |
                        'rate_limit_seconds' | 'log_retention_days',
                      lo: number,
                      hi: number,
                    ) =>
                      stored && String(config[key]) === String(stored[key])
                        ? stored[key]
                        : strictInt(config[key], lo, hi);
                    const maxUniqueIps = carry('max_unique_ips', 1, 1000);
                    const timeWindowHours = carry('time_window_hours', 1, 720);
                    const rateLimitSeconds = carry('rate_limit_seconds', 0, 86400);
                    const logRetentionDays = carry('log_retention_days', 0, 3650);
                    if (
                      maxUniqueIps === null ||
                      timeWindowHours === null ||
                      rateLimitSeconds === null ||
                      logRetentionDays === null
                    ) {
                      toast.error(t('settings.k002'));
                      return;
                    }
                      saveConfigMutation.mutate({
                        draft: configForm,
                        body: {
                          ...config,
                          max_unique_ips: maxUniqueIps,
                          time_window_hours: timeWindowHours,
                          rate_limit_seconds: rateLimitSeconds,
                          log_retention_days: logRetentionDays,
                        },
                      });
                  }}
                  disabled={saveConfigMutation.isPending || configQuery.isError}
                >
                  {t('themes.k004')}
                </Button>
                {configForm !== null && (
                  <Button type="button" variant="ghost" onClick={() => setConfigForm(null)}>
                    {t('subscribeGuard.k075')}
                  </Button>
                )}
              </div>
              <p className="text-xs text-muted">
                {t('subscribeGuard.k074')}
              </p>
            </div>
          )}
        </TabsContent>
      </Tabs>

      {/* 详情抽屉 */}
      <Dialog
        open={detailLog !== null || detailUser !== null}
        onOpenChange={(open) => {
          if (!open) {
            setDetailLog(null);
            setDetailUser(null);
          }
        }}
      >
        <DrawerContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>{t('subscribeGuard.k057')}</DialogTitle>
            <DialogDescription>
              {detailLog?.email ?? detailUser?.email ?? '—'}
              {detailLog?.user_id !== null && detailLog?.user_id !== undefined
                ? `（#${detailLog.user_id}）`
                : detailUser
                  ? `（#${detailUser.user_id}）`
                  : ''}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 space-y-5">
            {detailLog !== null && (
              <dl className="grid grid-cols-2 gap-x-4 gap-y-2 text-xs">
                <dt className="text-muted">{t('common.time')}</dt>
                <dd>{formatDateTime(detailLog.created_at)}</dd>
                <dt className="text-muted">IP</dt>
                <dd className="font-mono">{detailLog.ip}</dd>
                <dt className="text-muted">{t('subscribeGuard.k010')}</dt>
                <dd>{detailLog.ip_region ?? t('common.unknown')}</dd>
                <dt className="text-muted">{t('subscribeGuard.k011')}</dt>
                <dd>{detailLog.client}</dd>
                <dt className="text-muted">{t('loginLogs.k006')}</dt>
                <dd>
                  {detailLog.success
                    ? t('subscribeGuard.k058')
                    : t('subscribeGuard.k082', { v0: detailLog.failure_reason ?? t('subscribeGuard.k059') })}
                </dd>
                <dt className="text-muted">{t('subscribeGuard.k060')}</dt>
                <dd className="font-mono">{detailLog.token_prefix ?? '—'}</dd>
                <dt className="col-span-2 text-muted">{t('subscribeGuard.k061')}</dt>
                <dd className="col-span-2 break-all font-mono text-secondary">
                  {detailLog.user_agent ?? '—'}
                </dd>
              </dl>
            )}
            <div>
              <h3 className="text-xs font-medium">
                {t('subscribeGuard.k073', { v0: statsHours })}
              </h3>
              {detailQuery.isError ? (
                <LoadError query={detailQuery} />
              ) : detailQuery.isLoading ? (
                <p className="mt-2 text-sm text-secondary">{t('themes.k011')}</p>
              ) : detailQuery.data === undefined ? (
                <p className="mt-2 text-sm text-secondary">{t('subscribeGuard.k062')}</p>
              ) : (
                <div className="mt-2 space-y-1 text-xs">
                  <p className="text-secondary">
                    {t('subscribeGuard.k072', { v0: detailQuery.data.unique_ips, v1: detailQuery.data.total_pulls })}
                  </p>
                  {detailQuery.data.ips.map((ip) => (
                    <div
                      key={ip.ip}
                      className="flex items-center justify-between gap-2 rounded-lg bg-subtle/60 px-3 py-2"
                    >
                      <span className="font-mono">{ip.ip}</span>
                      <span className="text-secondary">{ip.region ?? t('common.unknown')}</span>
                      <span className="text-secondary">×{ip.pull_count}</span>
                      <span className="text-muted">{formatDateTime(ip.last_pull)}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
            {(detailLog || detailUser) && (
              <div className="flex items-center gap-2">
                {detailLog && banButton(detailLog, true)}
                {detailUser && banButton(detailUser, true)}
              </div>
            )}
          </div>
        </DrawerContent>
      </Dialog>

      <Dialog open={target !== null} onOpenChange={open => !open && !banPending && setTarget(null)}>
        <DrawerContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t(target?.unban ? 'subscribeGuard.k064' : 'subscribeGuard.k063')}</DialogTitle>
            <DialogDescription>
              {t(target?.unban ? 'subscribeGuard.k088' : 'subscribeGuard.k087', { v0: target?.email })}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 flex justify-end gap-2">
            <Button type="button" variant="ghost" disabled={banPending} onClick={() => setTarget(null)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant={target?.unban ? 'default' : 'danger'}
              disabled={banPending}
              onClick={() => { if (target) ban.mutate(target); }}
            >
              {t(target?.unban ? 'subscribeGuard.k068' : 'subscribeGuard.k069')}
            </Button>
          </div>
        </DrawerContent>
      </Dialog>

      {/* 清理日志确认 */}
      <Dialog open={confirmClean} onOpenChange={(o) => { if (!o && cleanMutation.isPending) return; if (!o) cleanSessionRef.current += 1; setConfirmClean(o); }}>
        <DrawerContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('subscribeGuard.k065')}</DialogTitle>
            <DialogDescription>
              {t('subscribeGuard.k067', { v0: validDays ?? '—' })}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 flex justify-end gap-2">
            <Button type="button" variant="ghost" disabled={cleanMutation.isPending} onClick={() => { if (!cleanMutation.isPending) { cleanSessionRef.current += 1; setConfirmClean(false); } }}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={cleanMutation.isPending || validDays === null}
              onClick={() => {
                if (validDays !== null) cleanMutation.mutate({ days: validDays, session: cleanSessionRef.current });
              }}
            >
              {t('subscribeGuard.k066')}
            </Button>
          </div>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
