import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Download, RefreshCw, Send, Upload } from 'lucide-react';
import { useMemo, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { LoadError } from '@/components/LoadError';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
import { Switch, Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/controls';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';
import { useWriteLock } from '@/lib/use-write-lock';

type ConfigItem = Schemas['TelegramSuiteConfigItemDto'];
type DeliveryRow = Schemas['DeliveryRow'];
type AuditRow = Schemas['AuditRow'];
type CheckinRow = Schemas['CheckinRow'];
type JackpotRow = Schemas['JackpotRow'];
type BroadcastRow = Schemas['BroadcastRow'];
type ReportRow = Schemas['ReportRow'];

type TabId =
  | 'overview'
  | 'config'
  | 'delivery'
  | 'audit'
  | 'checkins'
  | 'jackpots'
  | 'broadcasts'
  | 'reports';

const CONFIG_GROUPS: { title: string; keys: string[] }[] = [
  {
    title: 'telegramSuite.groupBasic',
    keys: ['admin_enabled', 'self_service', 'ticket_notify', 'ticket_image_hosts_enabled', 'ticket_image_hosts', 'group_join_url', 'notify_staff', 'self_reset_enabled', 'bot_payment_enabled', 'group_verify_enabled'],
  },
  {
    title: 'telegramSuite.groupNotify',
    keys: [
      'payment_notify',
      'order_notify',
      'reminder_enabled',
      'reminder_email',
      'security_tg',
      'security_email',
      'security_mail_subject',
      'security_mail_html',
    ],
  },
  {
    title: 'telegramSuite.groupCheckin',
    keys: [
      'checkin_enabled',
      'checkin_reward_type',
      'checkin_reward_min',
      'checkin_reward_max',
      'checkin_reward_decimals',
      'engagement_group_whitelist',
      'checkin_group_cleanup_seconds',
      'engagement_enabled',
      'engagement_group_chats',
      'engagement_group_cleanup_seconds',
      'engagement_pin_rank',
      'engagement_summary_enabled',
    ],
  },
  {
    title: 'telegramSuite.groupJackpot',
    keys: ['jackpot_enabled', 'jackpot_period', 'jackpot_reward_type', 'jackpot_reward_amount'],
  },
  {
    title: 'telegramSuite.groupReport',
    keys: ['report_enabled', 'report_chats', 'alert_enabled', 'alert_traffic_gb'],
  },
  {
    title: 'telegramSuite.groupBroadcast',
    keys: ['broadcast_enabled', 'broadcast_batch_size'],
  },
  {
    title: 'telegramSuite.groupChatCleanup',
    keys: ['chat_cleanup_enabled', 'chat_cleanup_delay_seconds'],
  },
];

function valueToString(value: unknown): string {
  if (typeof value === 'string') return value;
  if (typeof value === 'number' || typeof value === 'boolean') return String(value);
  return '';
}

function SuiteReadError({ query }: {
  query: { error: unknown; isFetching: boolean; refetch: () => Promise<unknown> };
}) {
  if (query.error instanceof ApiRequestError && query.error.status === 503 && query.error.code === 503) {
    return <div role="alert" className="flex flex-col items-start gap-2 text-sm text-danger">
      {t('telegramSuite.notInstalled')}
      <Button type="button" variant="outline" disabled={query.isFetching} onClick={() => void query.refetch()}>
        {t('login.k027')}
      </Button>
    </div>;
  }
  return <LoadError query={query} compact />;
}

export function TelegramSuitePage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [tab, setTab] = useState<TabId>('overview');
  const { runWrite } = useWriteLock();

  // Manual log cleanup: one button per log tab; the dialog is shared and
  // the kind decides which table the backend cleans.
  type SuiteLogKind = Schemas['TelegramSuiteLogKind'];
  const CLEANUP_TAB_LABEL_KEY: Record<SuiteLogKind, string> = {
    delivery: 'telegramSuite.tabDelivery',
    audit: 'telegramSuite.tabAudit',
    checkin: 'telegramSuite.tabCheckins',
    jackpot: 'telegramSuite.tabJackpots',
    broadcast: 'telegramSuite.tabBroadcasts',
    report: 'telegramSuite.tabReports',
  };
  const [cleanupKind, setCleanupKind] = useState<SuiteLogKind | null>(null);

  const invalidateSuite = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'telegram-suite'] });
  };

  // --- 概览 ---
  const dashboardQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'dashboard'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/dashboard', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  // --- 配置 ---
  const configQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'config'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/config', {
          params: { path: adminPathParams() },
        }),
      ),
  });
  const [edits, setEdits] = useState<Record<string, string | number | boolean>>({});
  const configItems = useMemo<ConfigItem[]>(
    () => configQuery.data?.items ?? [],
    [configQuery.data],
  );
  const configValue = (item: ConfigItem): string | number | boolean => {
    if (item.key in edits) return edits[item.key];
    return valueToString(item.value) === '' && typeof item.value !== 'string'
      ? (item.value as number | boolean)
      : item.value as string | number | boolean;
  };

  const saveConfigMutation = useMutation({
    mutationFn: async () => {
      const values: Record<string, string | number | boolean> = {};
      for (const item of configItems) {
        if (!(item.key in edits)) continue;
        const raw = edits[item.key];
        if (item.kind === 'number') {
          // C15-P2-6 (`round15_config_numeric_strict`): empty/
          // non-finite numeric text aborts, never becomes 0.
          const text = String(raw).trim();
          const n = Number(text);
          if (text === '' || !Number.isFinite(n)) {
            throw new Error(`${item.key}: ${t('settings.k002')}`);
          }
          values[item.key] = n;
        } else {
          values[item.key] = raw;
        }
      }
      await unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/telegram-suite/config', {
          params: { path: adminPathParams() },
          body: { values },
        }),
      );
      return values;
    },
    onSuccess: (values) => {
      // Round-14 C14-P2-5: clear only edits unchanged while
      // saving; newer edits survive.
      setEdits((cur) => {
        const next = { ...cur };
        for (const [k, v] of Object.entries(values)) {
          // C16-P2-5 (`round16_raw_snapshot_normalize`): numeric
          // edits are raw text ("5"), saved values are numbers
          // (5); compare converted forms or edits never clear.
          // Round-17 C17-P2-2 (`round17_telegram_snapshot_num`):
          // numeric edits compare by value ("5.0"/"05"/"+5"/
          // "5e0" all saved as 5), same口径 as Guard/Risk
          // sameConfigSnapshot; empty text never equals.
          const kind = configItems.find((item) => item.key === k)?.kind;
          const same =
            next[k] === v ||
            (kind === 'number' &&
              typeof v === 'number' &&
              String(next[k]).trim() !== '' &&
              Number(String(next[k]).trim()) === v) ||
            (kind !== 'number' && String(next[k]) === String(v));
          if (same) delete next[k];
        }
        return next;
      });
      toast.success(t('telegramSuite.saved', { count: Object.keys(values).length }));
      invalidateSuite();
    },
    onError: (err) => {
      toast.error(err instanceof Error ? err.message : t('telegramSuite.saveFailed'));
    },
  });

  const [restoreText, setRestoreText] = useState('');
  const [restorePreview, setRestorePreview] = useState<{ text: string; changes: string[] } | null>(null);
  const restoreMutation = useMutation({
    // C15-P2-2 (`round15_telegram_mutex`): vars snapshot the
    // restore text + edits; preview binds to its text.
    mutationFn: async (vars: {
      confirm: boolean;
      text: string;
      editsSnapshot: Record<string, string | number | boolean>;
    }) => {
      const parsed = JSON.parse(vars.text) as unknown;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/telegram-suite/restore', {
          params: { path: adminPathParams() },
          body: { json: parsed, confirm: vars.confirm },
        }),
      );
    },
    onSuccess: (data, vars) => {
      if (!vars.confirm) {
        setRestorePreview({ text: vars.text, changes: data.changes });
        if (data.changes.length === 0) toast.success(t('telegramSuite.restoreNoChange'));
      } else {
        setRestorePreview((cur) => (cur?.text === vars.text ? null : cur));
        setRestoreText((cur) => (cur === vars.text ? '' : cur));
        // Clear only edits unchanged since restore started;
        // in-flight edits survive.
        setEdits((cur) => {
          const next = { ...cur };
          for (const [k, v] of Object.entries(vars.editsSnapshot)) {
            if (next[k] === v) delete next[k];
          }
          return next;
        });
        toast.success(t('telegramSuite.restoreDone', { count: data.changes.length }));
        invalidateSuite();
      }
    },
    onError: (err) => {
      toast.error(err instanceof Error ? err.message : t('telegramSuite.restoreFailed'));
    },
  });

  const downloadBackup = async () => {
    try {
      const data = await unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/backup', {
          params: { path: adminPathParams() },
        }),
      );
      const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = 'telegram_suite_config.json';
      a.click();
      URL.revokeObjectURL(url);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : t('telegramSuite.backupFailed'));
    }
  };

  const syncCommandsMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/telegram-suite/sync-commands', {
          params: { path: adminPathParams() },
        }),
      ),
    onSuccess: () => toast.success(t('telegramSuite.commandsSynced')),
    onError: (err) => {
      toast.error(err instanceof Error ? err.message : t('telegramSuite.syncFailed'));
    },
  });

  const suiteMutex = useActionMutex();
  const suitePending = useMutexPendingList(suiteMutex, 'telegram-suite', [
    saveConfigMutation.isPending,
    restoreMutation.isPending,
    syncCommandsMutation.isPending,
  ]);

  // --- 投递 ---
  const [deliveryPage, setDeliveryPage] = useState(1);
  const [deliveryStatus, setDeliveryStatus] = useState('');
  const [detailDelivery, setDetailDelivery] = useState<DeliveryRow | null>(null);
  const deliveryTriggerId = useRef<string | null>(null);
  const openDelivery = (row: DeliveryRow) => {
    deliveryTriggerId.current = `suite-delivery-${row.id}`;
    setDetailDelivery(row);
  };
  const deliveryQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'delivery', deliveryPage, deliveryStatus],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/delivery', {
          params: {
            path: adminPathParams(),
            query: {
              current: deliveryPage,
              page_size: 15,
              status: deliveryStatus || undefined,
            },
          },
        }),
      ),
  });

  // --- 审计 ---
  const [auditPage, setAuditPage] = useState(1);
  const [auditAction, setAuditAction] = useState('');
  const auditQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'audit', auditPage, auditAction],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/audit', {
          params: {
            path: adminPathParams(),
            query: { current: auditPage, page_size: 15, action: auditAction || undefined },
          },
        }),
      ),
  });

  // --- 签到 ---
  const [checkinPage, setCheckinPage] = useState(1);
  const checkinQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'checkins', checkinPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/checkins', {
          params: {
            path: adminPathParams(),
            query: { current: checkinPage, page_size: 15 },
          },
        }),
      ),
  });

  // --- 奖池 ---
  const [jackpotPage, setJackpotPage] = useState(1);
  const jackpotQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'jackpots', jackpotPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/jackpots', {
          params: {
            path: adminPathParams(),
            query: { current: jackpotPage, page_size: 15 },
          },
        }),
      ),
  });

  // --- 广播 ---
  const [broadcastPage, setBroadcastPage] = useState(1);
  const broadcastQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'broadcasts', broadcastPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/broadcasts', {
          params: {
            path: adminPathParams(),
            query: { current: broadcastPage, page_size: 15 },
          },
        }),
      ),
  });

  // --- 报表 ---
  const [reportPage, setReportPage] = useState(1);
  const [detailReport, setDetailReport] = useState<ReportRow | null>(null);
  const reportTriggerId = useRef<string | null>(null);
  const openReport = (row: ReportRow) => {
    reportTriggerId.current = `suite-report-${row.id}`;
    setDetailReport(row);
  };
  const reportQuery = useQuery({
    queryKey: ['admin', 'telegram-suite', 'reports', reportPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/telegram-suite/reports', {
          params: {
            path: adminPathParams(),
            query: { current: reportPage, page_size: 15 },
          },
        }),
      ),
  });

  const deliveryColumns: ColumnDef<DeliveryRow>[] = [
    {
      accessorKey: 'dedupe_key',
      header: t('telegramSuite.colDedupeKey'),
      cell: ({ row }) => (
        <button
          type="button"
          id={`suite-delivery-${row.original.id}`}
          className="text-left text-brand underline-offset-4 hover:underline focus-visible:outline-brand"
          onClick={() => openDelivery(row.original)}
        >
          {row.original.dedupe_key}
        </button>
      ),
    },
    { accessorKey: 'channel', header: t('telegramSuite.colChannel') },
    { accessorKey: 'kind', header: t('telegramSuite.colKind') },
    { accessorKey: 'status', header: t('telegramSuite.colStatus') },
    { accessorKey: 'attempts', header: t('telegramSuite.colAttempts') },
    {
      accessorKey: 'created_at',
      header: t('telegramSuite.colCreatedAt'),
      cell: ({ row }) => (
        <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
      ),
    },
  ];

  const auditColumns: ColumnDef<AuditRow>[] = [
    { accessorKey: 'action', header: t('telegramSuite.colAction') },
    { accessorKey: 'actor_telegram_id', header: t('telegramSuite.colActor') },
    { accessorKey: 'target_user_id', header: t('telegramSuite.colTargetUser') },
    {
      accessorKey: 'created_at',
      header: t('telegramSuite.colCreatedAt'),
      cell: ({ row }) => (
        <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
      ),
    },
  ];

  const checkinColumns: ColumnDef<CheckinRow>[] = [
    { accessorKey: 'user_id', header: t('telegramSuite.colUserId') },
    { accessorKey: 'checkin_date', header: t('telegramSuite.colDate') },
    { accessorKey: 'reward_type', header: t('telegramSuite.colRewardType') },
    { accessorKey: 'reward_amount', header: t('telegramSuite.colRewardAmount') },
    {
      accessorKey: 'created_at',
      header: t('telegramSuite.colCreatedAt'),
      cell: ({ row }) => (
        <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
      ),
    },
  ];

  const jackpotColumns: ColumnDef<JackpotRow>[] = [
    { accessorKey: 'period_type', header: t('telegramSuite.colPeriodType') },
    { accessorKey: 'period_key', header: t('telegramSuite.colPeriodKey') },
    { accessorKey: 'user_id', header: t('telegramSuite.colUserId') },
    { accessorKey: 'reward_type', header: t('telegramSuite.colRewardType') },
    { accessorKey: 'reward_amount', header: t('telegramSuite.colRewardAmount') },
    {
      accessorKey: 'created_at',
      header: t('telegramSuite.colCreatedAt'),
      cell: ({ row }) => (
        <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
      ),
    },
  ];

  const broadcastColumns: ColumnDef<BroadcastRow>[] = [
    { accessorKey: 'id', header: 'ID' },
    { accessorKey: 'status', header: t('telegramSuite.colStatus') },
    { accessorKey: 'total', header: t('telegramSuite.colTotal') },
    { accessorKey: 'queued', header: t('telegramSuite.colQueued') },
    { accessorKey: 'skipped', header: t('telegramSuite.colSkipped') },
    { accessorKey: 'cursor_user_id', header: t('telegramSuite.colCursor') },
    {
      accessorKey: 'created_at',
      header: t('telegramSuite.colCreatedAt'),
      cell: ({ row }) => (
        <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
      ),
    },
  ];

  const reportColumns: ColumnDef<ReportRow>[] = [
    { accessorKey: 'period_type', header: t('telegramSuite.colPeriodType') },
    {
      accessorKey: 'period_key',
      header: t('telegramSuite.colPeriodKey'),
      cell: ({ row }) => (
        <button
          type="button"
          id={`suite-report-${row.original.id}`}
          className="text-left text-brand underline-offset-4 hover:underline focus-visible:outline-brand"
          onClick={() => openReport(row.original)}
        >
          {row.original.period_key}
        </button>
      ),
    },
    {
      accessorKey: 'created_at',
      header: t('telegramSuite.colCreatedAt'),
      cell: ({ row }) => (
        <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
      ),
    },
  ];

  const dashboard = dashboardQuery.data ?? null;
  const editedCount = Object.keys(edits).length;

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-lg font-semibold">{t('telegramSuite.title')}</h1>
          <p className="text-sm text-secondary">{t('telegramSuite.subtitle')}</p>
        </div>
        <div className="flex gap-2">
          <Button variant="outline" onClick={() => void runWrite(() => syncCommandsMutation.mutateAsync())} disabled={suitePending}>
            <Send className="size-4" />
            {t('telegramSuite.syncCommands')}
          </Button>
          <Button variant="outline" onClick={() => void invalidateSuite()}>
            <RefreshCw className="size-4" />
            {t('common.refresh')}
          </Button>
        </div>
      </div>

      <Tabs value={tab} onValueChange={(v) => setTab(v as TabId)}>
        <TabsList>
          <TabsTrigger value="overview">{t('telegramSuite.tabOverview')}</TabsTrigger>
          <TabsTrigger value="config">{t('telegramSuite.tabConfig')}</TabsTrigger>
          <TabsTrigger value="delivery">{t('telegramSuite.tabDelivery')}</TabsTrigger>
          <TabsTrigger value="audit">{t('telegramSuite.tabAudit')}</TabsTrigger>
          <TabsTrigger value="checkins">{t('telegramSuite.tabCheckins')}</TabsTrigger>
          <TabsTrigger value="jackpots">{t('telegramSuite.tabJackpots')}</TabsTrigger>
          <TabsTrigger value="broadcasts">{t('telegramSuite.tabBroadcasts')}</TabsTrigger>
          <TabsTrigger value="reports">{t('telegramSuite.tabReports')}</TabsTrigger>
        </TabsList>

        <TabsContent value="overview" className="mt-5">
          {dashboardQuery.isError && <SuiteReadError query={dashboardQuery} />}
          {dashboard === null ? (
            !dashboardQuery.isError && (
              <p className="text-sm text-secondary">{t('common.loading')}</p>
            )
          ) : (
            <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
              <div className="rounded-xl border border-border bg-surface p-4">
                <div className="text-xs text-secondary">{t('telegramSuite.boundUsers')}</div>
                <div className="mt-1 text-2xl font-semibold">{dashboard.bound_users}</div>
              </div>
              <div className="rounded-xl border border-border bg-surface p-4">
                <div className="text-xs text-secondary">{t('telegramSuite.checkinsToday')}</div>
                <div className="mt-1 text-2xl font-semibold">{dashboard.checkins_today}</div>
              </div>
              <div className="rounded-xl border border-border bg-surface p-4">
                <div className="text-xs text-secondary">{t('telegramSuite.deliveryByStatus')}</div>
                <div className="mt-1 space-y-0.5 text-sm">
                  {dashboard.delivery_by_status.length === 0 ? (
                    <span className="text-secondary">—</span>
                  ) : (
                    dashboard.delivery_by_status.map((s) => (
                      <div key={s.status} className="flex justify-between gap-2">
                        <span>{s.status}</span>
                        <span className="font-medium">{s.count}</span>
                      </div>
                    ))
                  )}
                </div>
              </div>
              <div className="rounded-xl border border-border bg-surface p-4">
                <div className="text-xs text-secondary">{t('telegramSuite.latestReport')}</div>
                <div className="mt-1 text-sm">
                  {dashboard.latest_report
                    ? `${dashboard.latest_report.period_type} ${dashboard.latest_report.period_key}`
                    : '—'}
                </div>
                <div className="mt-2 text-xs text-secondary">
                  {dashboard.latest_broadcast
                    ? `${t('telegramSuite.latestBroadcast')}: ${dashboard.latest_broadcast.status}`
                    : t('telegramSuite.noBroadcast')}
                </div>
              </div>
            </div>
          )}
        </TabsContent>

        <TabsContent value="config" className="mt-5">
          {configQuery.isError && <SuiteReadError query={configQuery} />}
          {configItems.length === 0 ? (
            (!configQuery.isError || configQuery.data) && (
              <p className="text-sm text-secondary">
                {configQuery.data ? t('common.noRecords') : t('common.loading')}
              </p>
            )
          ) : (
            <div className="space-y-6">
              {CONFIG_GROUPS.map((group) => {
                const items = group.keys
                  .map((key) => configItems.find((i) => i.key === key))
                  .filter((i): i is ConfigItem => Boolean(i));
                if (items.length === 0) return null;
                // Domain allowlist switch: when off, the hosts textarea is
                // disabled (its value is kept, not cleared) and any public
                // image domain renders; HTTPS/IP rules still apply.
                const hostsEnabledItem = items.find(
                  (i) => i.key === 'ticket_image_hosts_enabled',
                );
                const hostsEnabled = hostsEnabledItem
                  ? Boolean(configValue(hostsEnabledItem))
                  : true;
                return (
                  <section key={group.title} className="rounded-xl border border-border bg-surface p-4">
                    <h2 className="text-sm font-semibold">{t(group.title)}</h2>
                    <div className="mt-3 space-y-4">
                      {items.map((item) => (
                        <div key={item.key} className="grid gap-1.5">
                          <Label htmlFor={`ts-${item.key}`}>{item.label}</Label>
                          <p className="text-xs text-secondary">{item.description}</p>
                          {item.kind === 'boolean' ? (
                            <Switch
                              id={`ts-${item.key}`}
                              checked={Boolean(configValue(item))}
                              onCheckedChange={(v) =>
                                setEdits((prev) => ({ ...prev, [item.key]: v }))
                              }
                            />
                          ) : item.kind === 'text' ? (
                            <Textarea
                              id={`ts-${item.key}`}
                              value={String(configValue(item))}
                              disabled={
                                item.key === 'ticket_image_hosts' && !hostsEnabled
                              }
                              onChange={(e) =>
                                setEdits((prev) => ({ ...prev, [item.key]: e.target.value }))
                              }
                            />
                          ) : item.kind === 'number' ? (
                            <Input
                              id={`ts-${item.key}`}
                              type="number"
                              step="any"
                              value={String(configValue(item))}
                              onChange={(e) =>
                                setEdits((prev) => ({
                                  ...prev,
                                  // NaN would serialize to null in JSON.
                                  [item.key]: e.target.value,
                                }))
                              }
                            />
                          ) : (
                            <Input
                              id={`ts-${item.key}`}
                              value={String(configValue(item))}
                              onChange={(e) =>
                                setEdits((prev) => ({ ...prev, [item.key]: e.target.value }))
                              }
                            />
                          )}
                        </div>
                      ))}
                    </div>
                  </section>
                );
              })}
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  onClick={() => void runWrite(() => saveConfigMutation.mutateAsync())}
                  disabled={suitePending || editedCount === 0}
                >
                  {t('telegramSuite.saveConfig', { count: editedCount })}
                </Button>
                <Button variant="outline" onClick={() => void downloadBackup()}>
                  <Download className="size-4" />
                  {t('telegramSuite.backup')}
                </Button>
              </div>
              <section className="rounded-xl border border-border bg-surface p-4">
                <h2 id="suite-restore-title" className="text-sm font-semibold">{t('telegramSuite.restoreTitle')}</h2>
                <p className="mt-1 text-xs text-secondary">{t('telegramSuite.restoreHint')}</p>
                <Textarea
                  aria-labelledby="suite-restore-title"
                  className="mt-3 font-mono text-xs"
                  rows={6}
                  value={restoreText}
                  onChange={(e) => {
                    setRestoreText(e.target.value);
                    setRestorePreview(null);
                  }}
                  placeholder='{"format": "telegram_suite_config_v1", "values": {...}}'
                />
                <div className="mt-3 flex flex-wrap gap-2">
                  <Button
                    variant="outline"
                    disabled={!restoreText.trim() || suitePending}
                    onClick={() => void runWrite(() => restoreMutation.mutateAsync({ confirm: false, text: restoreText, editsSnapshot: { ...edits } }))}
                  >
                    <Upload className="size-4" />
                    {t('telegramSuite.restorePreview')}
                  </Button>
                  {restorePreview !== null && restorePreview.text === restoreText && restorePreview.changes.length > 0 && (
                    <Button
                      disabled={suitePending}
                      onClick={() => void runWrite(() => restoreMutation.mutateAsync({ confirm: true, text: restorePreview.text, editsSnapshot: { ...edits } }))}
                    >
                      {t('telegramSuite.restoreConfirm', { count: restorePreview.changes.length })}
                    </Button>
                  )}
                </div>
                {restorePreview !== null && restorePreview.text === restoreText && restorePreview.changes.length > 0 && (
                  <ul className="mt-3 space-y-1 rounded-lg bg-subtle p-3 font-mono text-xs">
                    {restorePreview.changes.map((line) => (
                      <li key={line}>{line}</li>
                    ))}
                  </ul>
                )}
              </section>
            </div>
          )}
        </TabsContent>

        <TabsContent value="delivery" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Input
              aria-label={t('telegramSuite.filterStatus')}
              className="w-48"
              placeholder={t('telegramSuite.filterStatus')}
              value={deliveryStatus}
              onChange={(e) => {
                setDeliveryStatus(e.target.value);
                setDeliveryPage(1);
              }}
            />
            <Button type="button" variant="outline" onClick={() => setCleanupKind('delivery')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          {deliveryQuery.isError && <SuiteReadError query={deliveryQuery} />}
          {(deliveryQuery.data || !deliveryQuery.isError) && (
          <DataTable
            columns={deliveryColumns}
            data={deliveryQuery.data?.list ?? []}
            isLoading={deliveryQuery.isLoading}
            getRowId={(row) => String(row.id)}
            onRowClick={openDelivery}
            pagination={deliveryQuery.data ? {
              page: deliveryPage,
              pageSize: 15,
              total: deliveryQuery.data?.total ?? 0,
              onPageChange: setDeliveryPage,
            } : undefined}
          />
          )}
        </TabsContent>

        <TabsContent value="audit" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Input
              aria-label={t('telegramSuite.filterAction')}
              className="w-48"
              placeholder={t('telegramSuite.filterAction')}
              value={auditAction}
              onChange={(e) => {
                setAuditAction(e.target.value);
                setAuditPage(1);
              }}
            />
            <Button type="button" variant="outline" onClick={() => setCleanupKind('audit')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          {auditQuery.isError && <SuiteReadError query={auditQuery} />}
          {(auditQuery.data || !auditQuery.isError) && (
          <DataTable
            columns={auditColumns}
            data={auditQuery.data?.list ?? []}
            isLoading={auditQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={auditQuery.data ? {
              page: auditPage,
              pageSize: 15,
              total: auditQuery.data?.total ?? 0,
              onPageChange: setAuditPage,
            } : undefined}
          />
          )}
        </TabsContent>

        <TabsContent value="checkins" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('checkin')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          {checkinQuery.isError && <SuiteReadError query={checkinQuery} />}
          {(checkinQuery.data || !checkinQuery.isError) && (
          <DataTable
            columns={checkinColumns}
            data={checkinQuery.data?.list ?? []}
            isLoading={checkinQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={checkinQuery.data ? {
              page: checkinPage,
              pageSize: 15,
              total: checkinQuery.data?.total ?? 0,
              onPageChange: setCheckinPage,
            } : undefined}
          />
          )}
        </TabsContent>

        <TabsContent value="jackpots" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('jackpot')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          {jackpotQuery.isError && <SuiteReadError query={jackpotQuery} />}
          {(jackpotQuery.data || !jackpotQuery.isError) && (
          <DataTable
            columns={jackpotColumns}
            data={jackpotQuery.data?.list ?? []}
            isLoading={jackpotQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={jackpotQuery.data ? {
              page: jackpotPage,
              pageSize: 15,
              total: jackpotQuery.data?.total ?? 0,
              onPageChange: setJackpotPage,
            } : undefined}
          />
          )}
        </TabsContent>

        <TabsContent value="broadcasts" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('broadcast')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          {broadcastQuery.isError && <SuiteReadError query={broadcastQuery} />}
          {(broadcastQuery.data || !broadcastQuery.isError) && (
          <DataTable
            columns={broadcastColumns}
            data={broadcastQuery.data?.list ?? []}
            isLoading={broadcastQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={broadcastQuery.data ? {
              page: broadcastPage,
              pageSize: 15,
              total: broadcastQuery.data?.total ?? 0,
              onPageChange: setBroadcastPage,
            } : undefined}
          />
          )}
        </TabsContent>

        <TabsContent value="reports" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('report')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          {reportQuery.isError && <SuiteReadError query={reportQuery} />}
          {(reportQuery.data || !reportQuery.isError) && (
          <DataTable
            columns={reportColumns}
            data={reportQuery.data?.list ?? []}
            isLoading={reportQuery.isLoading}
            getRowId={(row) => String(row.id)}
            onRowClick={openReport}
            pagination={reportQuery.data ? {
              page: reportPage,
              pageSize: 15,
              total: reportQuery.data?.total ?? 0,
              onPageChange: setReportPage,
            } : undefined}
          />
          )}
        </TabsContent>
      </Tabs>

      <Dialog open={detailDelivery !== null} onOpenChange={(open) => !open && setDetailDelivery(null)}>
        <DrawerContent
          onCloseAutoFocus={(event) => {
            const trigger =
              deliveryTriggerId.current &&
              document.getElementById(deliveryTriggerId.current);
            if (trigger) {
              event.preventDefault();
              trigger.focus();
            }
          }}
        >
          <DialogHeader>
            <DialogTitle>{t('telegramSuite.deliveryDetail')}</DialogTitle>
            <DialogDescription>{detailDelivery?.dedupe_key ?? ''}</DialogDescription>
          </DialogHeader>
          {detailDelivery && (
            <dl className="mt-4 space-y-2 text-sm">
              <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colChannel')}</dt><dd>{detailDelivery.channel}</dd></div>
              <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colKind')}</dt><dd>{detailDelivery.kind}</dd></div>
              <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colStatus')}</dt><dd>{detailDelivery.status}</dd></div>
              <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colAttempts')}</dt><dd>{detailDelivery.attempts}</dd></div>
              <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colRecipient')}</dt><dd className="break-all">{detailDelivery.recipient}</dd></div>
              {detailDelivery.reason && (
                <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colReason')}</dt><dd className="break-all">{detailDelivery.reason}</dd></div>
              )}
              <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colCreatedAt')}</dt><dd>{formatDateTime(detailDelivery.created_at)}</dd></div>
            </dl>
          )}
        </DrawerContent>
      </Dialog>

      <Dialog open={detailReport !== null} onOpenChange={(open) => !open && setDetailReport(null)}>
        <DrawerContent
          onCloseAutoFocus={(event) => {
            const trigger =
              reportTriggerId.current &&
              document.getElementById(reportTriggerId.current);
            if (trigger) {
              event.preventDefault();
              trigger.focus();
            }
          }}
        >
          <DialogHeader>
            <DialogTitle>
              {detailReport ? `${detailReport.period_type} ${detailReport.period_key}` : ''}
            </DialogTitle>
            <DialogDescription>
              {detailReport ? formatDateTime(detailReport.created_at) : ''}
            </DialogDescription>
          </DialogHeader>
          {detailReport && (
            <pre className="mt-4 max-h-[60vh] overflow-auto whitespace-pre-wrap rounded-lg bg-subtle p-3 text-xs">
              {detailReport.content}
            </pre>
          )}
        </DrawerContent>
      </Dialog>

      {/* Manual log cleanup: presets + custom date, preview first. One
          dialog shared by the six log tabs; `cleanupKind` decides which
          table the backend cleans. */}
      {cleanupKind !== null && (
        <LogCleanupDialog
          open
          onClose={() => setCleanupKind(null)}
          logName={t(CLEANUP_TAB_LABEL_KEY[cleanupKind])}
          allowCustomBefore
          cleanup={async (range: LogCleanupRange, dryRun: boolean, before?: string) =>
            unwrapEnvelope(
              await apiClient.POST('/api/v2/{secure_path}/system/telegram-suite/cleanup', {
                params: { path: adminPathParams() },
                body: { kind: cleanupKind, range, dry_run: dryRun, before: before ?? null },
              }),
            )
          }
          onDeleted={() => {
            setDeliveryPage(1);
            setAuditPage(1);
            setCheckinPage(1);
            setJackpotPage(1);
            setBroadcastPage(1);
            setReportPage(1);
            invalidateSuite();
          }}
        />
      )}
    </div>
  );
}
