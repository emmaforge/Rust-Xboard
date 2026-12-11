import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Download, RefreshCw, Send, Upload } from 'lucide-react';
import { useMemo, useState } from 'react';
import {
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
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

export function TelegramSuitePage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [tab, setTab] = useState<TabId>('overview');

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
        if (item.key in edits) values[item.key] = edits[item.key];
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/telegram-suite/config', {
          params: { path: adminPathParams() },
          body: { values },
        }),
      );
    },
    onSuccess: (data) => {
      setEdits({});
      toast.success(t('telegramSuite.saved', { count: data.saved.length }));
      invalidateSuite();
    },
    onError: (err) => {
      toast.error(err instanceof Error ? err.message : t('telegramSuite.saveFailed'));
    },
  });

  const [restoreText, setRestoreText] = useState('');
  const [restorePreview, setRestorePreview] = useState<string[] | null>(null);
  const restoreMutation = useMutation({
    mutationFn: async (confirm: boolean) => {
      const parsed = JSON.parse(restoreText) as unknown;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/telegram-suite/restore', {
          params: { path: adminPathParams() },
          body: { json: parsed, confirm },
        }),
      );
    },
    onSuccess: (data, confirm) => {
      if (!confirm) {
        setRestorePreview(data.changes);
        if (data.changes.length === 0) toast.success(t('telegramSuite.restoreNoChange'));
      } else {
        setRestorePreview(null);
        setRestoreText('');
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

  // --- 投递 ---
  const [deliveryPage, setDeliveryPage] = useState(1);
  const [deliveryStatus, setDeliveryStatus] = useState('');
  const [detailDelivery, setDetailDelivery] = useState<DeliveryRow | null>(null);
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
    { accessorKey: 'dedupe_key', header: t('telegramSuite.colDedupeKey') },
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
    { accessorKey: 'period_key', header: t('telegramSuite.colPeriodKey') },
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
          <Button variant="outline" onClick={() => syncCommandsMutation.mutate()} disabled={syncCommandsMutation.isPending}>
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
          {dashboardQuery.isError ? (
            <p className="text-sm text-danger">{t('telegramSuite.notInstalled')}</p>
          ) : dashboard === null ? (
            <p className="text-sm text-secondary">{t('common.loading')}</p>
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
          {configQuery.isError ? (
            <p className="text-sm text-danger">{t('telegramSuite.notInstalled')}</p>
          ) : configItems.length === 0 ? (
            <p className="text-sm text-secondary">{t('common.loading')}</p>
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
                                  [item.key]: Number(e.target.value),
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
                  onClick={() => saveConfigMutation.mutate()}
                  disabled={saveConfigMutation.isPending || editedCount === 0}
                >
                  {t('telegramSuite.saveConfig', { count: editedCount })}
                </Button>
                <Button variant="outline" onClick={() => void downloadBackup()}>
                  <Download className="size-4" />
                  {t('telegramSuite.backup')}
                </Button>
              </div>
              <section className="rounded-xl border border-border bg-surface p-4">
                <h2 className="text-sm font-semibold">{t('telegramSuite.restoreTitle')}</h2>
                <p className="mt-1 text-xs text-secondary">{t('telegramSuite.restoreHint')}</p>
                <Textarea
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
                    disabled={!restoreText.trim() || restoreMutation.isPending}
                    onClick={() => restoreMutation.mutate(false)}
                  >
                    <Upload className="size-4" />
                    {t('telegramSuite.restorePreview')}
                  </Button>
                  {restorePreview !== null && restorePreview.length > 0 && (
                    <Button
                      disabled={restoreMutation.isPending}
                      onClick={() => restoreMutation.mutate(true)}
                    >
                      {t('telegramSuite.restoreConfirm', { count: restorePreview.length })}
                    </Button>
                  )}
                </div>
                {restorePreview !== null && restorePreview.length > 0 && (
                  <ul className="mt-3 space-y-1 rounded-lg bg-subtle p-3 font-mono text-xs">
                    {restorePreview.map((line) => (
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
          <DataTable
            columns={deliveryColumns}
            data={deliveryQuery.data?.list ?? []}
            isLoading={deliveryQuery.isLoading}
            getRowId={(row) => String(row.id)}
            onRowClick={setDetailDelivery}
            pagination={{
              page: deliveryPage,
              pageSize: 15,
              total: deliveryQuery.data?.total ?? 0,
              onPageChange: setDeliveryPage,
            }}
          />
        </TabsContent>

        <TabsContent value="audit" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Input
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
          <DataTable
            columns={auditColumns}
            data={auditQuery.data?.list ?? []}
            isLoading={auditQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={{
              page: auditPage,
              pageSize: 15,
              total: auditQuery.data?.total ?? 0,
              onPageChange: setAuditPage,
            }}
          />
        </TabsContent>

        <TabsContent value="checkins" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('checkin')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          <DataTable
            columns={checkinColumns}
            data={checkinQuery.data?.list ?? []}
            isLoading={checkinQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={{
              page: checkinPage,
              pageSize: 15,
              total: checkinQuery.data?.total ?? 0,
              onPageChange: setCheckinPage,
            }}
          />
        </TabsContent>

        <TabsContent value="jackpots" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('jackpot')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          <DataTable
            columns={jackpotColumns}
            data={jackpotQuery.data?.list ?? []}
            isLoading={jackpotQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={{
              page: jackpotPage,
              pageSize: 15,
              total: jackpotQuery.data?.total ?? 0,
              onPageChange: setJackpotPage,
            }}
          />
        </TabsContent>

        <TabsContent value="broadcasts" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('broadcast')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          <DataTable
            columns={broadcastColumns}
            data={broadcastQuery.data?.list ?? []}
            isLoading={broadcastQuery.isLoading}
            getRowId={(row) => String(row.id)}
            pagination={{
              page: broadcastPage,
              pageSize: 15,
              total: broadcastQuery.data?.total ?? 0,
              onPageChange: setBroadcastPage,
            }}
          />
        </TabsContent>

        <TabsContent value="reports" className="mt-5">
          <div className="mb-3 flex flex-wrap gap-2">
            <Button type="button" variant="outline" onClick={() => setCleanupKind('report')}>
              {t('logCleanup.k001')}
            </Button>
          </div>
          <DataTable
            columns={reportColumns}
            data={reportQuery.data?.list ?? []}
            isLoading={reportQuery.isLoading}
            getRowId={(row) => String(row.id)}
            onRowClick={setDetailReport}
            pagination={{
              page: reportPage,
              pageSize: 15,
              total: reportQuery.data?.total ?? 0,
              onPageChange: setReportPage,
            }}
          />
        </TabsContent>
      </Tabs>

      <Dialog open={detailDelivery !== null} onOpenChange={(open) => !open && setDetailDelivery(null)}>
        <DrawerContent>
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
              <div className="flex justify-between gap-4"><dt className="text-secondary">Recipient</dt><dd className="break-all">{detailDelivery.recipient}</dd></div>
              {detailDelivery.reason && (
                <div className="flex justify-between gap-4"><dt className="text-secondary">Reason</dt><dd className="break-all">{detailDelivery.reason}</dd></div>
              )}
              <div className="flex justify-between gap-4"><dt className="text-secondary">{t('telegramSuite.colCreatedAt')}</dt><dd>{formatDateTime(detailDelivery.created_at)}</dd></div>
            </dl>
          )}
        </DrawerContent>
      </Dialog>

      <Dialog open={detailReport !== null} onOpenChange={(open) => !open && setDetailReport(null)}>
        <DrawerContent>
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
