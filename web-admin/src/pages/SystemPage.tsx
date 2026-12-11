import { useQuery } from '@tanstack/react-query';
import { useMemo, useState } from 'react';
import { adminPathParams, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { formatBytes, formatDateTime } from '@/lib/format';
import { t } from '@/i18n';

export function SystemPage() {
  const [resetPage, setResetPage] = useState(1);
  const [cleanupOpen, setCleanupOpen] = useState(false);

  const statusQuery = useQuery({
    queryKey: ['admin', 'system-status'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getSystemStatus', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const redisCacheQuery = useQuery({
    queryKey: ['admin', 'redis-cache'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/redisCache', {
          params: { path: adminPathParams() },
        }),
      ),
    refetchInterval: 15_000,
  });

  const queueQuery = useQuery({
    queryKey: ['admin', 'queue-stats'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getQueueStats', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const resetLogsQuery = useQuery({
    queryKey: ['admin', 'traffic-reset-logs', resetPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/traffic-reset/logs', {
          params: {
            path: adminPathParams(),
            query: { page: resetPage, per_page: 15 },
          },
        }),
      ),
  });

  const resetColumns = useMemo<ColumnDef<Schemas['TrafficResetLogItemDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => <span className="font-mono text-xs">#{row.original.id}</span>,
      },
      {
        accessorKey: 'user_email',
        header: t('system.k001'),
        cell: ({ row }) => (
          <span className="text-xs font-medium">
            {row.original.user_email ?? `#${row.original.user_id}`}
          </span>
        ),
      },
      {
        accessorKey: 'reset_type_name',
        header: t('system.k002'),
      },
      {
        accessorKey: 'trigger_source_name',
        header: t('system.k003'),
      },
      {
        id: 'old_traffic',
        header: t('system.k004'),
        enableSorting: false,
        cell: ({ row }) => (
          <span className="text-xs font-medium text-foreground">
            {row.original.old_traffic?.formatted || formatBytes(row.original.old_traffic?.total)}
          </span>
        ),
      },
      {
        accessorKey: 'reset_time',
        header: t('system.k005'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.reset_time)}</span>
        ),
      },
    ],
    [],
  );

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('system.k006')}</h1>
        <p className="text-xs text-secondary">
          {t('system.k015')}
        </p>
      </div>

      {/* Runtime Cards */}
      <div className="grid grid-cols-2 gap-4 sm:grid-cols-5">
        <div className="rounded-xl border border-border bg-surface p-4">
          <span className="text-xs text-secondary">{t('system.k007')}</span>
          <p className="mt-1 text-lg font-semibold text-foreground">
            {statusQuery.data?.schedule ? t('system.k008') : t('system.k009')}
          </p>
        </div>
        <div className="rounded-xl border border-border bg-surface p-4">
          <span className="text-xs text-secondary">{t('dashboard.k036')}</span>
          <p className="mt-1 text-lg font-semibold text-foreground">
            {queueQuery.data?.status ? t('dashboard.k034') : t('dashboard.k015')}
          </p>
        </div>
        <div className="rounded-xl border border-border bg-surface p-4">
          <span className="text-xs text-secondary">{t('system.k010')}</span>
          <p
            className={
              redisCacheQuery.data?.state === 'active'
                ? 'mt-1 text-lg font-semibold text-emerald-600 dark:text-emerald-400'
                : redisCacheQuery.data?.state === 'fallback'
                  ? 'mt-1 text-lg font-semibold text-amber-600 dark:text-amber-400'
                  : 'mt-1 text-lg font-semibold text-foreground'
            }
          >
            {redisCacheQuery.data?.state === 'active'
              ? t('system.k011')
              : redisCacheQuery.data?.state === 'fallback'
                ? t('system.k012')
                : t('system.k013')}
          </p>
        </div>
        <div className="rounded-xl border border-border bg-surface p-4 tabular-nums">
          <span className="text-xs text-secondary">{t('dashboard.k039')}</span>
          <p className="mt-1 text-lg font-semibold text-foreground">
            {queueQuery.data?.recentJobs ?? 0}
          </p>
        </div>
        <div className="rounded-xl border border-border bg-surface p-4 tabular-nums">
          <span className="text-xs text-secondary">{t('dashboard.k040')}</span>
          <p className="mt-1 text-lg font-semibold text-danger">
            {queueQuery.data?.failedJobs ?? 0}
          </p>
        </div>
      </div>

      <div className="space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h2 className="text-sm font-semibold text-foreground">{t('system.k014')}</h2>
          <Button type="button" variant="outline" onClick={() => setCleanupOpen(true)}>
            {t('logCleanup.k001')}
          </Button>
        </div>
        <DataTable
          columns={resetColumns}
          data={resetLogsQuery.data?.data ?? []}
          isLoading={resetLogsQuery.isLoading}
          pagination={{
            page: resetPage,
            pageSize: 15,
            total: resetLogsQuery.data?.pagination.total ?? 0,
            onPageChange: setResetPage,
          }}
        />
      </div>

      {/* Manual cleanup of the traffic-reset flow records only; user traffic
          data itself is never touched by this endpoint. */}
      <LogCleanupDialog
        open={cleanupOpen}
        onClose={() => setCleanupOpen(false)}
        logName={t('system.k014')}
        cleanup={async (range: LogCleanupRange, dryRun: boolean) =>
          unwrapEnvelope(
            await apiClient.POST('/api/v2/{secure_path}/traffic-reset/logs/cleanup', {
              params: { path: adminPathParams() },
              body: { range, dry_run: dryRun },
            }),
          )
        }
        onDeleted={() => {
          setResetPage(1);
          void resetLogsQuery.refetch();
        }}
      />
    </div>
  );
}
