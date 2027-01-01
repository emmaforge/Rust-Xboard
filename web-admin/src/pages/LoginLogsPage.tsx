import { useQuery } from '@tanstack/react-query';
import { useMemo, useState } from 'react';
import { adminPathParams, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { DetailDrawer, DetailField, ResultBadge } from '@/components/ui/detail-drawer';
import { Input, Select } from '@/components/ui/input';
import { formatDateTime } from '@/lib/format';
import { useT } from '@/i18n';

export function LoginLogsPage() {
  const [page, setPage] = useState(1);
  const [keyword, setKeyword] = useState('');
  const [successFilter, setSuccessFilter] = useState<'all' | 'success' | 'failure'>('all');
  const [selectedLog, setSelectedLog] = useState<Schemas['UserLoginLogItemDto'] | null>(null);
  const [cleanupOpen, setCleanupOpen] = useState(false);
  const t = useT();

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
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('loginLogs.k002'),
        cell: ({ row }) => (
          <span className="text-xs font-medium">
            {row.original.email}
            {row.original.user_id === null && (
              <span className="ml-1 text-muted">{t('loginLogs.k003')}</span>
            )}
          </span>
        ),
      },
      {
        accessorKey: 'ip',
        header: t('loginLogs.k004'),
        cell: ({ row }) => (
          <span className="font-mono text-xs text-secondary">{row.original.ip}</span>
        ),
      },
      {
        accessorKey: 'device',
        header: t('loginLogs.k005'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{row.original.device}</span>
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
          <span className="text-xs text-secondary">{row.original.failure_reason ?? '—'}</span>
        ),
      },
    ],
    [t],
  );

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('loginLogs.k008')}</h1>
        <p className="text-xs text-secondary">
          {t('loginLogs.k013')}
        </p>
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <div className="w-72">
          <Input
            aria-label={t('loginLogs.k009')}
            placeholder={t('loginLogs.k009')}
            value={keyword}
            onChange={(e) => {
              setKeyword(e.target.value);
              setPage(1);
            }}
          />
        </div>
        <Select
          className="w-36"
          aria-label={t('loginLogs.k006')}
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
        <Button type="button" variant="outline" onClick={() => setCleanupOpen(true)}>
          {t('logCleanup.k001')}
        </Button>
      </div>

      {logsQuery.isError && (
        <div role="alert" className="flex items-center justify-between gap-3 text-danger">
          {t('common.loadFailed')}
          <Button
            type="button"
            variant="outline"
            disabled={logsQuery.isFetching}
            onClick={() => void logsQuery.refetch()}
          >
            {t('login.k027')}
          </Button>
        </div>
      )}
      {(!logsQuery.isError || logsQuery.data) && (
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
      )}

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
          if (page === 1) void logsQuery.refetch();
          else setPage(1);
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
                <span className="text-xs text-muted">
                  — {t('loginLogs.k003')}
                </span>
              ) : (
                <span className="font-mono text-xs">#{selectedLog.user_id}</span>
              )}
            </DetailField>
            <DetailField label={t('loginLogs.k004')}>
              <span className="font-mono text-xs">{selectedLog.ip}</span>
            </DetailField>
            <DetailField label={t('loginLogs.k005')}>
              <span className="text-xs">{selectedLog.device}</span>
            </DetailField>
            <DetailField label={t('loginLogs.k015')}>
              {selectedLog.user_agent ? (
                <pre className="max-h-48 overflow-auto rounded-xl border border-border bg-subtle/50 p-3 font-mono text-xs whitespace-pre-wrap break-all">
                  {selectedLog.user_agent}
                </pre>
              ) : (
                <span className="text-xs text-muted">—</span>
              )}
            </DetailField>
            <DetailField label={t('loginLogs.k006')}>
              <ResultBadge success={selectedLog.success} />
            </DetailField>
            <DetailField label={t('loginLogs.k007')}>
              <span className="text-xs">{selectedLog.failure_reason ?? '—'}</span>
            </DetailField>
            <DetailField label={t('loginLogs.k001')}>
              <span className="text-xs">{formatDateTime(selectedLog.created_at)}</span>
            </DetailField>
          </>
        )}
      </DetailDrawer>
    </div>
  );
}
