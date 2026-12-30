import { pollingInterval } from '@/lib/polling';
import { useQuery } from '@tanstack/react-query';
import { useMemo, useState } from 'react';
import { adminPathParams, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
import { PageHero } from '@/components/layout/PageHero';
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
        cell: ({ row }) => (
          <span className="font-mono text-sm font-semibold text-secondary">#{row.original.id}</span>
        ),
      },
      {
        accessorKey: 'user_email',
        header: t('system.k001'),
        cell: ({ row }) => (
          <span className="text-[15px] font-semibold text-foreground">
            {row.original.user_email ?? `#${row.original.user_id}`}
          </span>
        ),
      },
      {
        accessorKey: 'reset_type_name',
        header: t('system.k002'),
        cell: ({ row }) => (
          <span className="inline-flex min-h-8 items-center rounded-full bg-brand-soft px-3 py-1 text-[13px] font-bold text-brand">
            {row.original.reset_type_name}
          </span>
        ),
      },
      {
        accessorKey: 'trigger_source_name',
        header: t('system.k003'),
        cell: ({ row }) => (
          <span className="text-sm font-medium text-secondary">
            {row.original.trigger_source_name}
          </span>
        ),
      },
      {
        id: 'old_traffic',
        header: t('system.k004'),
        enableSorting: false,
        cell: ({ row }) => (
          <span className="font-display text-lg font-[750] text-foreground tabular-nums">
            {row.original.old_traffic?.formatted || formatBytes(row.original.old_traffic?.total)}
          </span>
        ),
      },
      {
        accessorKey: 'reset_time',
        header: t('system.k005'),
        cell: ({ row }) => (
          <span className="text-sm font-medium text-secondary tabular-nums">
            {formatDateTime(row.original.reset_time)}
          </span>
        ),
      },
    ],
    [],
  );

  // Derived display values for the runtime board (loaded data only).
  const schedulerReady = statusQuery.data?.schedule === true;
  const queueRunning = queueQuery.data?.status === true;
  const redisState = redisCacheQuery.data?.state;
  const recentJobs = queueQuery.data?.recentJobs ?? 0;
  const failedJobs = queueQuery.data?.failedJobs ?? 0;
  const resetTotal = resetLogsQuery.data?.pagination.total ?? 0;

  return (
    <div className="space-y-6">
      <PageHero
        title={t('system.k006')}
        description={t('system.k015')}
        statValue={resetTotal}
        statLabel={t('system.k014')}
      />

      {/* Asymmetric runtime board: ink core panel, cache/throughput
          stack, and a full-height failure figure. */}
      <div className="grid gap-4 lg:grid-cols-12">
        <section className="xb-soft-panel overflow-hidden rounded-[1.25rem] lg:col-span-5">
          <div className="flex h-full flex-col p-5 sm:p-8">
            <div className="mb-6 h-1 w-12 rounded-full bg-brand" aria-hidden="true" />
            <div className="space-y-0">
              <div className="flex flex-wrap items-center justify-between gap-3 pb-6">
                <div>
                  <p className="text-sm font-semibold opacity-70">{t('system.k007')}</p>
                  <p className="mt-1.5 font-display text-3xl font-[750] tracking-[-0.02em]">
                    {schedulerReady ? t('system.k008') : t('system.k009')}
                  </p>
                </div>
                <span
                  className={
                    schedulerReady
                      ? 'h-3.5 w-3.5 shrink-0 rounded-full bg-success-bright'
                      : 'h-3.5 w-3.5 shrink-0 rounded-full bg-warning-bright'
                  }
                  aria-hidden="true"
                />
              </div>
              <div className="flex flex-wrap items-center justify-between gap-3 border-t border-white/15 pt-6">
                <div>
                  <p className="text-sm font-semibold opacity-70">{t('dashboard.k036')}</p>
                  <p className="mt-1.5 font-display text-3xl font-[750] tracking-[-0.02em]">
                    {queueRunning ? t('dashboard.k034') : t('dashboard.k015')}
                  </p>
                </div>
                <span
                  className={
                    queueRunning
                      ? 'h-3.5 w-3.5 shrink-0 rounded-full bg-success-bright'
                      : 'h-3.5 w-3.5 shrink-0 rounded-full bg-warning-bright'
                  }
                  aria-hidden="true"
                />
              </div>
            </div>
          </div>
        </section>

        <div className="grid gap-4 sm:grid-cols-2 lg:col-span-4 lg:grid-cols-1">
          <section className="rounded-[1.75rem] border border-border bg-surface p-6 sm:p-7">
            <p className="text-sm font-semibold text-secondary">{t('system.k010')}</p>
            <p
              className={
                redisState === 'active'
                  ? 'mt-2 font-display text-[2rem] leading-tight font-[750] tracking-[-0.02em] text-brand'
                  : redisState === 'fallback'
                    ? 'mt-2 font-display text-[2rem] leading-tight font-[750] tracking-[-0.02em] text-warning'
                    : 'mt-2 font-display text-[2rem] leading-tight font-[750] tracking-[-0.02em] text-foreground'
              }
            >
              {redisState === 'active'
                ? t('system.k011')
                : redisState === 'fallback'
                  ? t('system.k012')
                  : t('system.k013')}
            </p>
          </section>
          <section className="rounded-[1.75rem] border border-border bg-surface p-6 sm:p-7">
            <p className="text-sm font-semibold text-secondary">{t('dashboard.k039')}</p>
            <p className="mt-2 font-display text-[2.75rem] leading-none font-[750] tracking-[-0.03em] text-foreground tabular-nums">
              {recentJobs}
            </p>
          </section>
        </div>

        <section className="flex flex-col justify-between rounded-[1.75rem] border border-border bg-surface p-6 sm:p-7 lg:col-span-3">
          <p className="text-sm font-semibold text-secondary">{t('dashboard.k040')}</p>
          <p
            className={
              failedJobs > 0
                ? 'mt-6 font-display text-[4.5rem] leading-none font-[750] tracking-[-0.03em] text-danger tabular-nums'
                : 'mt-6 font-display text-[4.5rem] leading-none font-[750] tracking-[-0.03em] text-foreground tabular-nums'
            }
          >
            {failedJobs}
          </p>
        </section>
      </div>

      <section className="space-y-4">
        <div className="flex flex-wrap items-end justify-between gap-3 px-1">
          <div>
            <h2 className="text-2xl font-[750] tracking-[-0.02em] text-foreground">
              {t('system.k014')}
            </h2>
            <p className="mt-1 text-sm font-medium text-secondary tabular-nums">
              {resetTotal}
            </p>
          </div>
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
      </section>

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
