import { pollingInterval } from '@/lib/polling';
import { useQuery } from '@tanstack/react-query';
import { useMemo, useState } from 'react';
import { adminPathParams, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { LoadError } from '@/components/LoadError';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { formatBytes, formatDateTime } from '@/lib/format';
import { useT } from '@/i18n';

export function SystemPage() {
  const t = useT();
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
    refetchInterval: pollingInterval(15_000),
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
    [t],
  );

  const schedulerReady = statusQuery.data?.schedule;
  const queueRunning = queueQuery.data?.status;
  const redisState = redisCacheQuery.data?.state;
  const recentJobs = queueQuery.data?.recentJobs;
  const failedJobs = queueQuery.data?.failedJobs;
  const resetTotal = resetLogsQuery.data?.pagination.total;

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
            {schedulerReady === true
              ? t('system.k008')
              : schedulerReady === false
                ? t('system.k009')
                : '—'}
          </p>
          {statusQuery.isError && (
            <div className="mt-2">
              <LoadError query={statusQuery} compact />
            </div>
          )}
        </div>
        <div className="rounded-xl border border-border bg-surface p-4">
          <span className="text-xs text-secondary">{t('dashboard.k036')}</span>
          <p className="mt-1 text-lg font-semibold text-foreground">
            {queueRunning === true
              ? t('dashboard.k034')
              : queueRunning === false
                ? t('dashboard.k015')
                : '—'}
          </p>
          {queueQuery.isError && (
            <div className="mt-2">
              <LoadError query={queueQuery} compact />
            </div>
          )}
        </div>
        <div className="rounded-xl border border-border bg-surface p-4">
          <span className="text-xs text-secondary">{t('system.k010')}</span>
          <p
            className={
              redisState === 'active'
                ? 'mt-1 text-lg font-semibold text-emerald-600 dark:text-emerald-400'
                : redisState === 'fallback'
                  ? 'mt-1 text-lg font-semibold text-amber-600 dark:text-amber-400'
                  : 'mt-1 text-lg font-semibold text-foreground'
            }
          >
            {redisState === 'active'
              ? t('system.k011')
              : redisState === 'fallback'
                ? t('system.k012')
                : redisState === 'disabled'
                  ? t('system.k013')
                  : '—'}
          </p>
          {redisCacheQuery.isError && (
            <div className="mt-2">
              <LoadError query={redisCacheQuery} compact />
            </div>
          )}
        </div>
        <div className="rounded-xl border border-border bg-surface p-4 tabular-nums">
          <span className="text-xs text-secondary">{t('dashboard.k039')}</span>
          <p className="mt-1 text-lg font-semibold text-foreground">
            {recentJobs ?? '—'}
          </p>
        </div>
        <div className="rounded-xl border border-border bg-surface p-4 tabular-nums">
          <span className="text-xs text-secondary">{t('dashboard.k040')}</span>
          <p
            className={
              (failedJobs ?? 0) > 0
                ? 'mt-1 text-lg font-semibold text-danger'
                : 'mt-1 text-lg font-semibold text-foreground'
            }
          >
            {failedJobs ?? '—'}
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
        {resetLogsQuery.isError && <LoadError query={resetLogsQuery} />}
        {(!resetLogsQuery.isError || resetLogsQuery.data) && (
          <DataTable
            columns={resetColumns}
            data={resetLogsQuery.data?.data ?? []}
            isLoading={resetLogsQuery.isLoading}
            pagination={{
              page: resetPage,
              pageSize: 15,
              total: resetTotal ?? 0,
              onPageChange: setResetPage,
            }}
          />
        )}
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
          if (resetPage === 1) void resetLogsQuery.refetch();
          else setResetPage(1);
        }}
      />
    </div>
  );
}
