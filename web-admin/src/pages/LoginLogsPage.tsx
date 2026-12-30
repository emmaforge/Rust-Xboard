import { useQuery } from '@tanstack/react-query';
import { useMemo, useState } from 'react';
import { adminPathParams, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
import { PageHero } from '@/components/layout/PageHero';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { DetailDrawer, DetailField, ResultBadge } from '@/components/ui/detail-drawer';
import { Input, Select } from '@/components/ui/input';
import { formatDateTime } from '@/lib/format';
import { t } from '@/i18n';

export function LoginLogsPage() {
  const [page, setPage] = useState(1);
  const [keyword, setKeyword] = useState('');
  const [successFilter, setSuccessFilter] = useState<'all' | 'success' | 'failure'>('all');
  const [selectedLog, setSelectedLog] = useState<Schemas['UserLoginLogItemDto'] | null>(null);
  const [cleanupOpen, setCleanupOpen] = useState(false);

  const logsQuery = useQuery({
    queryKey: ['admin', 'user-login-logs', page, keyword.trim(), successFilter],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getUserLoginLog', {
          params: {
            path: adminPathParams(),
            query: {
              current: page,
              page_size: 15,
              keyword: keyword.trim() || undefined,
              success:
                successFilter === 'all' ? undefined : successFilter === 'success',
            },
          },
        }),
      ),
  });

  const columns = useMemo<ColumnDef<Schemas['UserLoginLogItemDto']>[]>(
    () => [
      {
        accessorKey: 'created_at',
        header: t('loginLogs.k001'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-sm font-medium">
            {row.original.email}
            {row.original.user_id === null && (
              <span className="ml-1 text-secondary">{t('loginLogs.k003')}</span>
            )}
          </span>
        ),
      },
      {
        accessorKey: 'ip',
        header: t('loginLogs.k004'),
        cell: ({ row }) => (
          <span className="font-mono text-sm text-secondary">{row.original.ip}</span>
        ),
      },
      {
        accessorKey: 'device',
        header: t('loginLogs.k005'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{row.original.device}</span>
        ),
      },
      {
        id: 'result',
        header: t('loginLogs.k006'),
        cell: ({ row }) => <ResultBadge success={row.original.success} />,
      },
      {
        accessorKey: 'failure_reason',
        header: t('loginLogs.k007'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{row.original.failure_reason ?? '—'}</span>
        ),
      },
    ],
    [],
  );

  const rows = logsQuery.data?.data ?? [];
  const pageSuccess = rows.filter((r) => r.success).length;
  const pageFailure = rows.length - pageSuccess;

  return (
    <div className="space-y-6">
      <PageHero
        title={t('loginLogs.k008')}
        description={t('loginLogs.k013')}
        statValue={logsQuery.data?.total ?? '—'}
        statLabel={t('loginLogs.k008')}
      />

      <div className="grid items-start gap-5 lg:grid-cols-[300px_minmax(0,1fr)]">
        {/* Ledger rail: page tally + time span, filters stacked beneath */}
        <aside className="space-y-5 lg:sticky lg:top-24">
          <div className="xb-hero-stat overflow-hidden rounded-[1.25rem] p-6">
            <p className="xb-hero-stat-label text-sm font-semibold">{t('loginLogs.k006')}</p>
            <div className="mt-4 grid grid-cols-2 divide-x divide-white/15">
              <div className="pr-4">
                <div className="font-display text-4xl font-[750] tabular-nums">{pageSuccess}</div>
                <div className="xb-hero-stat-label mt-1 text-sm">{t('loginLogs.k011')}</div>
              </div>
              <div className="pl-4">
                <div className="font-display text-4xl font-[750] tabular-nums">{pageFailure}</div>
                <div className="xb-hero-stat-label mt-1 text-sm">{t('loginLogs.k012')}</div>
              </div>
            </div>
            <div className="mt-6 space-y-0 border-t border-white/15 pt-4">
              <div className="flex gap-3">
                <span className="mt-1.5 h-2.5 w-2.5 shrink-0 rounded-full bg-brand-bright" aria-hidden="true" />
                <div className="min-w-0 pb-4">
                  <div className="xb-hero-stat-label text-sm">{t('loginLogs.k001')}</div>
                  <div className="truncate text-[0.9375rem] font-semibold tabular-nums">
                    {rows[0] ? formatDateTime(rows[0].created_at) : '—'}
                  </div>
                </div>
              </div>
              <div className="flex gap-3">
                <span className="mt-1.5 h-2.5 w-2.5 shrink-0 rounded-full border-2 border-brand-bright" aria-hidden="true" />
                <div className="min-w-0">
                  <div className="xb-hero-stat-label text-sm">{t('loginLogs.k001')}</div>
                  <div className="truncate text-[0.9375rem] font-semibold tabular-nums">
                    {rows.length > 0 ? formatDateTime(rows[rows.length - 1].created_at) : '—'}
                  </div>
                </div>
              </div>
            </div>
          </div>

          <div className="space-y-3 rounded-[1.25rem] border border-border bg-surface p-5">
        <div>
          <Input
            placeholder={t('loginLogs.k009')}
            value={keyword}
            onChange={(e) => {
              setKeyword(e.target.value);
              setPage(1);
            }}
          />
        </div>
        <Select
          className="w-full"
          value={successFilter}
          onChange={(e) => {
            setSuccessFilter(e.target.value as 'all' | 'success' | 'failure');
            setPage(1);
          }}
        >
          <option value="all">{t('loginLogs.k010')}</option>
          <option value="success">{t('loginLogs.k011')}</option>
          <option value="failure">{t('loginLogs.k012')}</option>
        </Select>
        <Button type="button" variant="outline" className="w-full" onClick={() => setCleanupOpen(true)}>
          {t('logCleanup.k001')}
        </Button>
          </div>
        </aside>

        <div className="min-w-0 space-y-4">
          <div className="xb-section-rule">
            <h2>{t('loginLogs.k008')}</h2>
            <span className="text-sm font-semibold text-secondary tabular-nums">
              {logsQuery.data?.total ?? 0}
            </span>
          </div>
      <DataTable
        columns={columns}
        data={logsQuery.data?.data ?? []}
        isLoading={logsQuery.isLoading}
        onRowClick={setSelectedLog}
        pagination={{
          page,
          pageSize: 15,
          total: logsQuery.data?.total ?? 0,
          onPageChange: setPage,
        }}
      />
        </div>
      </div>

      {/* Manual log cleanup: preview count first, delete only on confirm. */}
      <LogCleanupDialog
        open={cleanupOpen}
        onClose={() => setCleanupOpen(false)}
        logName={t('loginLogs.k008')}
        cleanup={async (range: LogCleanupRange, dryRun: boolean) =>
          unwrapEnvelope(
            await apiClient.POST('/api/v2/{secure_path}/system/cleanupLoginLogs', {
              params: { path: adminPathParams() },
              body: { range, dry_run: dryRun },
            }),
          )
        }
        onDeleted={() => {
          setPage(1);
          void logsQuery.refetch();
        }}
      />

      {/* Login-attempt detail drawer (same shell as audit / job-run rows) */}
      <DetailDrawer
        open={selectedLog !== null}
        onClose={() => setSelectedLog(null)}
        title={selectedLog ? `${t('loginLogs.k016')} #${selectedLog.id}` : ''}
      >
        {selectedLog && (
          <>
            <DetailField label={t('loginLogs.k002')}>
              <span className="font-medium">{selectedLog.email}</span>
            </DetailField>
            <DetailField label={t('loginLogs.k014')}>
              {selectedLog.user_id === null ? (
                <span className="text-sm text-secondary">
                  — {t('loginLogs.k003')}
                </span>
              ) : (
                <span className="font-mono text-sm">#{selectedLog.user_id}</span>
              )}
            </DetailField>
            <DetailField label={t('loginLogs.k004')}>
              <span className="font-mono text-sm">{selectedLog.ip}</span>
            </DetailField>
            <DetailField label={t('loginLogs.k005')}>
              <span className="text-sm">{selectedLog.device}</span>
            </DetailField>
            <DetailField label={t('loginLogs.k015')}>
              {selectedLog.user_agent ? (
                <pre className="max-h-48 overflow-auto rounded-xl border border-border bg-subtle/50 p-3 font-mono text-sm whitespace-pre-wrap break-all">
                  {selectedLog.user_agent}
                </pre>
              ) : (
                <span className="text-sm text-secondary">—</span>
              )}
            </DetailField>
            <DetailField label={t('loginLogs.k006')}>
              <ResultBadge success={selectedLog.success} />
            </DetailField>
            <DetailField label={t('loginLogs.k007')}>
              <span className="text-sm">{selectedLog.failure_reason ?? '—'}</span>
            </DetailField>
            <DetailField label={t('loginLogs.k001')}>
              <span className="text-sm">{formatDateTime(selectedLog.created_at)}</span>
            </DetailField>
          </>
        )}
      </DetailDrawer>
    </div>
  );
}
