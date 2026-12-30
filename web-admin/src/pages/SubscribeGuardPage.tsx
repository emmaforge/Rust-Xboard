import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertTriangle, Ban, Download, Globe, Users } from 'lucide-react';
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
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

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

// C16-P2-5 (`round16_raw_snapshot_normalize`): raw-text numeric
// fields ("5") must compare equal to the converted body (5),
// otherwise the form never clears after a successful save.
function sameConfigSnapshot(
  cur: Record<string, unknown>,
  body: Record<string, unknown>,
): boolean {
  const numericKeys = new Set(['max_unique_ips','time_window_hours','rate_limit_seconds','log_retention_days']);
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

function actionLabel(action: string): string {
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

function dateToStartTs(date: string): number | undefined {
  if (!date) return undefined;
  return Math.floor(new Date(`${date}T00:00:00+08:00`).getTime() / 1000);
}

function dateToEndTs(date: string): number | undefined {
  if (!date) return undefined;
  return Math.floor(new Date(`${date}T23:59:59+08:00`).getTime() / 1000);
}

export function SubscribeGuardPage() {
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
  const [detailUser, setDetailUser] = useState<{
    user_id: number;
    email?: string | null;
    user_banned?: boolean;
  } | null>(null);
  const [confirmBan, setConfirmBan] = useState<{ user_id: number; email?: string | null } | null>(
    null,
  );
  const [confirmUnban, setConfirmUnban] = useState<{
    user_id: number;
    email?: string | null;
  } | null>(null);
  const [cleanDays, setCleanDays] = useState('30');
  const [confirmClean, setConfirmClean] = useState(false);
  // C16-P2-4 (`round16_dialog_session`)
  const cleanSessionRef = useRef(0);

  const invalidateGuard = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'subscribe-guard'] });
  };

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
              start_ts: dateToStartTs(logsStart),
              end_ts: dateToEndTs(logsEnd),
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
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/user-ip-detail', {
          params: {
            path: adminPathParams(),
            query: { user_id: detailUserId!, hours: statsHours },
          },
        }),
      ),
  });

  const configQuery = useQuery({
    queryKey: ['admin', 'subscribe-guard', 'config'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/subscribe-guard/config', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const [configForm, setConfigForm] = useState<GuardForm | null>(null);
  const config = configForm ?? configQuery.data ?? null;

  const banMutation = useMutation({
    mutationFn: async (user_id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-guard/ban', {
          params: { path: adminPathParams() },
          body: { user_id },
        }),
      ),
    onSuccess: (_data, user_id) => {
      toast.success(t('subscribeGuard.k004'));
      // Round-14 C14-P2-3: identity close -- a late success must
      // not close a newly opened confirm for another user.
      setConfirmBan((cur) => (cur?.user_id === user_id ? null : cur));
      setDetailLog((cur) => (cur?.user_id === user_id ? null : cur));
      setDetailUser((cur) => (cur?.user_id === user_id ? null : cur));
      invalidateGuard();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('subscribeGuard.k005'));
    },
  });

  const unbanMutation = useMutation({
    mutationFn: async (user_id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-guard/unban', {
          params: { path: adminPathParams() },
          body: { user_id },
        }),
      ),
    onSuccess: (_data, user_id) => {
      toast.success(t('subscribeGuard.k006'));
      setConfirmUnban((cur) => (cur?.user_id === user_id ? null : cur));
      setDetailLog((cur) => (cur?.user_id === user_id ? null : cur));
      setDetailUser((cur) => (cur?.user_id === user_id ? null : cur));
      invalidateGuard();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('subscribeGuard.k007'));
    },
  });

  const cleanMutation = useMutation({
    mutationFn: async (vars: { days: number; session: number }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-guard/clean-logs', {
          params: { path: adminPathParams() },
          body: { days: vars.days },
        }),
      ),
    onSuccess: (data, vars) => {
      // clean-logs returns `ApiEnvelope<Value>` (`{deleted: n}`); the
      // generated type is `{}` so the count is read via a narrow cast.
      const deleted = (data as unknown as { deleted?: number } | null)?.deleted ?? 0;
      toast.success(t('subscribeGuard.k084', { v0: deleted }));
      if (cleanSessionRef.current === vars.session) setConfirmClean(false);
      invalidateGuard();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('subscribeGuard.k008'));
    },
  });

  const saveConfigMutation = useMutation({
    mutationFn: async (body: Schemas['SubscribeGuardConfigDto']) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/subscribe-guard/config', {
          params: { path: adminPathParams() },
          body,
        }),
      ),
    onSuccess: (_data, body) => {
      toast.success(t('subscribeGuard.k009'));
      // Round-14 C14-P2-5: snapshot compare -- edits made while
      // saving survive (only clear an unchanged form).
      setConfigForm((cur) =>
        cur !== null &&
        sameConfigSnapshot(
          cur as unknown as Record<string, unknown>,
          body as unknown as Record<string, unknown>,
        )
          ? null
          : cur,
      );
      invalidateGuard();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('settings.k002'));
    },
  });

  // Round-14 C14-P2-3: ban/unban share one mutex.
  const banMutex = useActionMutex();
  const banPending = useMutexPendingList(banMutex, 'subscribe-guard-ban', [
    banMutation.isPending,
    unbanMutation.isPending,
  ]);

  const logColumns = useMemo<ColumnDef<LogRow>[]>(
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
            {row.original.user_id === null && (
              <span className="ml-1 text-secondary">{t('loginLogs.k003')}</span>
            )}
          </span>
        ),
      },
      {
        accessorKey: 'ip',
        header: 'IP',
        cell: ({ row }) => (
          <span className="font-mono text-sm text-secondary">{row.original.ip}</span>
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
        accessorKey: 'client',
        header: t('subscribeGuard.k011'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{row.original.client}</span>
        ),
      },
      {
        id: 'result',
        header: t('loginLogs.k006'),
        cell: ({ row }) =>
          row.original.success ? (
            <span className="rounded bg-success/10 px-2.5 py-1 text-sm font-semibold text-success">
              {t('subscribeGuard.k058')}
            </span>
          ) : (
            <span className="rounded bg-danger/10 px-2 py-0.5 text-sm font-medium text-danger">
              {t('updates.k007')}
            </span>
          ),
      },
      {
        accessorKey: 'failure_reason',
        header: t('loginLogs.k007'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{row.original.failure_reason ?? '—'}</span>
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
                setDetailLog(row.original);
                setDetailUser(null);
              }}
            >
              {t('subscribeGuard.k081')}
            </Button>
            {row.original.user_id !== null &&
              (row.original.user_banned ? (
                <Button
                  type="button"
                  variant="ghost"
                  className="text-success hover:text-success"
                  onClick={(e) => {
                    e.stopPropagation();
                    if (!banPending) setConfirmUnban({
                      user_id: row.original.user_id!,
                      email: row.original.email,
                    });
                  }}
                >
                  {t('subscribeGuard.k070')}
                </Button>
              ) : (
                <Button
                  type="button"
                  variant="ghost"
                  className="text-danger hover:text-danger"
                  onClick={(e) => {
                    e.stopPropagation();
                    if (!banPending) setConfirmBan({
                      user_id: row.original.user_id!,
                      email: row.original.email,
                    });
                  }}
                >
                  {t('subscribeGuard.k071')}
                </Button>
              ))}
          </div>
        ),
      },
    ],
    [banPending],
  );

  const statsColumns = useMemo<ColumnDef<UserStatRow>[]>(
    () => [
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-sm font-medium">{row.original.email ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'unique_ips',
        header: t('subscribeGuard.k012'),
        cell: ({ row }) => (
          <span
            className={
              row.original.unique_ips >= 5
                ? 'text-sm font-semibold text-danger'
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
          <span className="text-sm text-secondary">{row.original.total_pulls}</span>
        ),
      },
      {
        accessorKey: 'last_pull',
        header: t('subscribeGuard.k014'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{formatDateTime(row.original.last_pull)}</span>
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
              onClick={() => {
                setDetailUser({
                  user_id: row.original.user_id,
                  email: row.original.email,
                  user_banned: row.original.user_banned,
                });
                setDetailLog(null);
              }}
            >
              {t('subscribeGuard.k081')}
            </Button>
            {row.original.user_banned ? (
              <Button
                type="button"
                variant="ghost"
                className="text-success hover:text-success"
                onClick={() =>
                  (!banPending && setConfirmUnban({ user_id: row.original.user_id, email: row.original.email }))
                }
              >
                {t('subscribeGuard.k070')}
              </Button>
            ) : (
              <Button
                type="button"
                variant="ghost"
                className="text-danger hover:text-danger"
                onClick={() =>
                  (!banPending && setConfirmBan({ user_id: row.original.user_id, email: row.original.email }))
                }
              >
                {t('subscribeGuard.k071')}
              </Button>
            )}
          </div>
        ),
      },
    ],
    [banPending],
  );

  const abuseColumns = useMemo<ColumnDef<AbuseRow>[]>(
    () => [
      {
        accessorKey: 'created_at',
        header: t('subscribeGuard.k015'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-sm font-medium">{row.original.email ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'unique_ip_count',
        header: t('subscribeGuard.k012'),
        cell: ({ row }) => (
          <span className="text-sm font-semibold text-danger">{row.original.unique_ip_count}</span>
        ),
      },
      {
        accessorKey: 'action_taken',
        header: t('subscribeGuard.k016'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{actionLabel(row.original.action_taken)}</span>
        ),
      },
      {
        accessorKey: 'ip_list',
        header: t('subscribeGuard.k017'),
        cell: ({ row }) => {
          const ips = abuseIpList(row.original.ip_list);
          return (
            <span className="font-mono text-sm text-secondary">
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
        cell: ({ row }) => (
          <div className="flex items-center gap-1">
            <Button
              type="button"
              variant="ghost"
              onClick={() => {
                setDetailUser({
                  user_id: row.original.user_id,
                  email: row.original.email,
                  user_banned: row.original.user_banned,
                });
                setDetailLog(null);
              }}
            >
              {t('subscribeGuard.k081')}
            </Button>
            {row.original.user_banned ? (
              <Button
                type="button"
                variant="ghost"
                className="text-success hover:text-success"
                onClick={() =>
                  (!banPending && setConfirmUnban({ user_id: row.original.user_id, email: row.original.email }))
                }
              >
                {t('subscribeGuard.k070')}
              </Button>
            ) : (
              <Button
                type="button"
                variant="ghost"
                className="text-danger hover:text-danger"
                onClick={() =>
                  (!banPending && setConfirmBan({ user_id: row.original.user_id, email: row.original.email }))
                }
              >
                {t('subscribeGuard.k071')}
              </Button>
            )}
          </div>
        ),
      },
    ],
    [banPending],
  );

  const d = dashboardQuery.data;
  const statCards = [
    { label: t('subscribeGuard.k018'), value: d?.today_pulls ?? 0, icon: Download, hint: t('subscribeGuard.k019') },
    { label: t('subscribeGuard.k020'), value: d?.today_users ?? 0, icon: Users, hint: t('subscribeGuard.k021') },
    {
      label: t('subscribeGuard.k022'),
      value: d?.suspicious_users ?? 0,
      icon: AlertTriangle,
      hint: t('subscribeGuard.k023'),
    },
    { label: t('subscribeGuard.k024'), value: d?.total_abuse ?? 0, icon: Ban, hint: t('subscribeGuard.k025') },
    { label: t('subscribeGuard.k026'), value: d?.total_logs ?? 0, icon: Globe, hint: t('subscribeGuard.k027') },
  ];

  return (
    <div className="space-y-6">
      
      <PageHero
        title={t('shell.k015')}
        description={t('subscribeGuard.k080')}
        statValue={d?.suspicious_users ?? '—'}
        statLabel={t('subscribeGuard.k022')}
      />

      {/* Shield console strip: one ink band, ruled cells, no card confetti */}
      <section className="xb-hero-stat overflow-hidden rounded-[1.25rem]">
        <div className="grid grid-cols-2 gap-px bg-white/10 sm:grid-cols-3 xl:grid-cols-5">
          {statCards.map((card) => (
            <div key={card.label} className="xb-hero-stat p-5 sm:p-6">
              <div className="flex items-center justify-between gap-2">
                <span className="xb-hero-stat-label text-sm font-semibold">{card.label}</span>
                <card.icon className="h-4 w-4 shrink-0 text-brand-bright" />
              </div>
              <div className="mt-3 font-display text-[2.25rem] leading-none font-[750] tabular-nums">
                {card.value}
              </div>
              <p className="xb-hero-stat-label mt-2 text-sm leading-relaxed">{card.hint}</p>
            </div>
          ))}
        </div>
      </section>

      <Tabs value={tab} onValueChange={(v) => setTab(v as typeof tab)}>
        <TabsList>
          <TabsTrigger value="logs">{t('subscribeGuard.k028')}</TabsTrigger>
          <TabsTrigger value="users">{t('subscribeGuard.k029')}</TabsTrigger>
          <TabsTrigger value="abuse">{t('subscribeGuard.k030')}</TabsTrigger>
          <TabsTrigger value="config">{t('plugins.k015')}</TabsTrigger>
        </TabsList>

        <TabsContent value="logs" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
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
            <span className="text-sm text-secondary">{t('subscribeGuard.k032')}</span>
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
                onChange={(e) => setCleanDays(e.target.value.replace(/[^0-9]/g, ''))}
                placeholder={t('subscribeGuard.k033')}
              />
              <Button
                type="button"
                variant="outline"
                disabled={cleanMutation.isPending}
                onClick={() => { if (cleanMutation.isPending) return; cleanSessionRef.current += 1; setConfirmClean(true); }}
              >
                {t('subscribeGuard.k079')}
              </Button>
            </div>
          </div>
          <DataTable
            columns={logColumns}
            data={logsQuery.data?.data ?? []}
            isLoading={logsQuery.isLoading}
            pagination={{
              page: logsPage,
              pageSize: 15,
              total: logsQuery.data?.total ?? 0,
              onPageChange: setLogsPage,
            }}
          />
        </TabsContent>

        <TabsContent value="users" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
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
            <p className="text-sm text-secondary">{t('subscribeGuard.k040')}</p>
          </div>
          <DataTable
            columns={statsColumns}
            data={statsQuery.data?.data ?? []}
            isLoading={statsQuery.isLoading}
            pagination={{
              page: statsPage,
              pageSize: 15,
              total: statsQuery.data?.total ?? 0,
              onPageChange: setStatsPage,
            }}
          />
        </TabsContent>

        <TabsContent value="abuse" className="mt-5 space-y-4">
          <div className="flex flex-wrap items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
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
          <DataTable
            columns={abuseColumns}
            data={abuseQuery.data?.data ?? []}
            isLoading={abuseQuery.isLoading}
            pagination={{
              page: abusePage,
              pageSize: 15,
              total: abuseQuery.data?.total ?? 0,
              onPageChange: setAbusePage,
            }}
          />
        </TabsContent>

        <TabsContent value="config" className="mt-5">
          {configQuery.isError ? (
            <div className="xb-surface max-w-3xl space-y-3 rounded-2xl p-5">
              <p className="text-sm text-secondary">{t('subscribeGuard.k085')}</p>
              <Button variant="outline" onClick={() => configQuery.refetch()}>
                {t('subscribeGuard.k086')}
              </Button>
            </div>
          ) : config === null ? (
            <p className="text-sm text-secondary">{t('subscribeGuard.k042')}</p>
          ) : (
            <div className="grid items-start gap-5 xl:grid-cols-[minmax(0,1fr)_320px]">
            <div className="space-y-5 rounded-[1.25rem] border border-border bg-surface p-6 sm:p-7">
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
                  <p className="mt-1 text-sm text-secondary">{t('subscribeGuard.k044')}</p>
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
                  <p className="mt-1 text-sm text-secondary">{t('subscribeGuard.k051')}</p>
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
                  <p className="mt-1 text-sm text-secondary">{t('subscribeGuard.k053')}</p>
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
                <p className="mt-1 text-sm text-secondary">{t('subscribeGuard.k056')}</p>
              </div>
              <div className="grid gap-3 sm:grid-cols-3">
                <label className="flex min-h-11 items-center gap-3 rounded-xl border border-border bg-subtle/40 px-4 py-2 text-sm font-semibold cursor-pointer">
                  <Switch
                    checked={config.enable_subnet_grouping}
                    onCheckedChange={(v) =>
                      setConfigForm({ ...config, enable_subnet_grouping: v })
                    }
                  />
                  {t('subscribeGuard.k078')}
                </label>
                <label className="flex min-h-11 items-center gap-3 rounded-xl border border-border bg-subtle/40 px-4 py-2 text-sm font-semibold cursor-pointer">
                  <Switch
                    checked={config.enable_telegram_notify}
                    onCheckedChange={(v) =>
                      setConfigForm({ ...config, enable_telegram_notify: v })
                    }
                  />
                  {t('subscribeGuard.k077')}
                </label>
                <label className="flex min-h-11 items-center gap-3 rounded-xl border border-border bg-subtle/40 px-4 py-2 text-sm font-semibold cursor-pointer">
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
                      ...config,
                      max_unique_ips: maxUniqueIps,
                      time_window_hours: timeWindowHours,
                      rate_limit_seconds: rateLimitSeconds,
                      log_retention_days: logRetentionDays,
                    });
                  }}
                  disabled={saveConfigMutation.isPending}
                >
                  {t('themes.k004')}
                </Button>
                {configForm !== null && (
                  <Button type="button" variant="ghost" onClick={() => setConfigForm(null)}>
                    {t('subscribeGuard.k075')}
                  </Button>
                )}
              </div>
              <p className="text-sm leading-relaxed text-secondary">
                {t('subscribeGuard.k074')}
              </p>
            </div>
            {/* Live summary rail: the shield as currently dialled in */}
            <aside className="xb-hero-stat rounded-[1.25rem] p-6 xl:sticky xl:top-24">
              <p className="xb-hero-stat-label text-sm font-semibold">{t('plugins.k015')}</p>
              <div className="mt-3 font-display text-2xl font-[750]">{actionLabel(config.action_mode)}</div>
              <dl className="mt-5 space-y-3 border-t border-white/15 pt-5 text-sm">
                <div className="flex items-baseline justify-between gap-3">
                  <dt className="xb-hero-stat-label">{t('subscribeGuard.k043')}</dt>
                  <dd className="font-display text-xl font-[750] tabular-nums">{config.max_unique_ips}</dd>
                </div>
                <div className="flex items-baseline justify-between gap-3">
                  <dt className="xb-hero-stat-label">{t('subscribeGuard.k045')}</dt>
                  <dd className="font-display text-xl font-[750] tabular-nums">{config.time_window_hours}</dd>
                </div>
                <div className="flex items-baseline justify-between gap-3">
                  <dt className="xb-hero-stat-label">{t('subscribeGuard.k050')}</dt>
                  <dd className="font-display text-xl font-[750] tabular-nums">{config.rate_limit_seconds}</dd>
                </div>
                <div className="flex items-baseline justify-between gap-3">
                  <dt className="xb-hero-stat-label">{t('subscribeGuard.k052')}</dt>
                  <dd className="font-display text-xl font-[750] tabular-nums">{config.log_retention_days}</dd>
                </div>
              </dl>
            </aside>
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
              <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-6 gap-y-3 text-[0.9375rem]">
                <dt className="text-secondary">{t('common.time')}</dt>
                <dd>{formatDateTime(detailLog.created_at)}</dd>
                <dt className="text-secondary">IP</dt>
                <dd className="font-mono">{detailLog.ip}</dd>
                <dt className="text-secondary">{t('subscribeGuard.k010')}</dt>
                <dd>{detailLog.ip_region ?? t('common.unknown')}</dd>
                <dt className="text-secondary">{t('subscribeGuard.k011')}</dt>
                <dd>{detailLog.client}</dd>
                <dt className="text-secondary">{t('loginLogs.k006')}</dt>
                <dd>
                  {detailLog.success
                    ? t('subscribeGuard.k058')
                    : t('subscribeGuard.k082', { v0: detailLog.failure_reason ?? t('subscribeGuard.k059') })}
                </dd>
                <dt className="text-secondary">{t('subscribeGuard.k060')}</dt>
                <dd className="font-mono">{detailLog.token_prefix ?? '—'}</dd>
                <dt className="col-span-2 text-secondary">{t('subscribeGuard.k061')}</dt>
                <dd className="col-span-2 break-all font-mono text-secondary">
                  {detailLog.user_agent ?? '—'}
                </dd>
              </dl>
            )}
            <div>
              <h3 className="text-sm font-medium">
                {t('subscribeGuard.k073', { v0: statsHours })}
              </h3>
              {detailQuery.isLoading ? (
                <p className="mt-2 text-sm text-secondary">{t('themes.k011')}</p>
              ) : detailQuery.data === undefined ? (
                <p className="mt-2 text-sm text-secondary">{t('subscribeGuard.k062')}</p>
              ) : (
                <div className="mt-2 space-y-1 text-sm">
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
                      <span className="text-secondary">{formatDateTime(ip.last_pull)}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
            {detailUserId !== null &&
              (detailLog?.user_banned ?? detailUser?.user_banned ?? false ? (
                <div className="flex items-center gap-2">
                  <Button
                    type="button"
                    variant="outline"
                    className="text-success hover:text-success"
                    onClick={() =>
                      !banPending && setConfirmUnban({
                        user_id: detailUserId,
                        email: detailLog?.email ?? detailUser?.email ?? undefined,
                      })
                    }
                  >
                    {t('subscribeGuard.k070')}
                  </Button>
                </div>
              ) : (
                <div className="flex items-center gap-2">
                  <Button
                    type="button"
                    variant="danger"
                    onClick={() =>
                      !banPending && setConfirmBan({
                        user_id: detailUserId,
                        email: detailLog?.email ?? detailUser?.email ?? undefined,
                      })
                    }
                  >
                    {t('subscribeGuard.k071')}
                  </Button>
                </div>
              ))}
          </div>
        </DrawerContent>
      </Dialog>

      {/* 封禁确认 */}
      <Dialog open={confirmBan !== null} onOpenChange={(open) => !open && !banPending && setConfirmBan(null)}>
        <DrawerContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('subscribeGuard.k063')}</DialogTitle>
            <DialogDescription>
              {t('subscribeGuard.k087', {
                v0: confirmBan?.email ?? `#${confirmBan?.user_id}`,
              })}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 flex justify-end gap-2">
            <Button type="button" variant="ghost" disabled={banPending} onClick={() => { if (!banPending) setConfirmBan(null); }}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={banPending}
              onClick={() => { if (!banPending && confirmBan) banMutation.mutate(confirmBan.user_id); }}
            >
              {t('subscribeGuard.k069')}
            </Button>
          </div>
        </DrawerContent>
      </Dialog>

      {/* 解封确认 */}
      <Dialog open={confirmUnban !== null} onOpenChange={(open) => !open && !banPending && setConfirmUnban(null)}>
        <DrawerContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('subscribeGuard.k064')}</DialogTitle>
            <DialogDescription>
              {t('subscribeGuard.k088', {
                v0: confirmUnban?.email ?? `#${confirmUnban?.user_id}`,
              })}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 flex justify-end gap-2">
            <Button type="button" variant="ghost" disabled={banPending} onClick={() => { if (!banPending) setConfirmUnban(null); }}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              disabled={banPending}
              onClick={() => { if (!banPending && confirmUnban) unbanMutation.mutate(confirmUnban.user_id); }}
            >
              {t('subscribeGuard.k068')}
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
              {t('subscribeGuard.k067', { v0: strictInt(cleanDays, 0, 36500) ?? '—' })}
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
              {t('subscribeGuard.k066')}
            </Button>
          </div>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
