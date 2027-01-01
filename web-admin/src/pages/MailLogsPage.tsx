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

const TEMPLATE_OPTIONS = ['verify', 'notify', 'remindExpire', 'remindTraffic', 'mailLogin'] as const;

// The API uses a half-open interval of Beijing calendar days.
function boundary(date: string, nextDay = false) {
  const start = Date.parse(date + 'T00:00:00+08:00');
  return new Date(start + (nextDay ? 86_400_000 : 0)).toISOString().replace('.000Z', 'Z');
}

export function MailLogsPage() {
  const [page, setPage] = useState(1);
  const [keyword, setKeyword] = useState('');
  const [templateFilter, setTemplateFilter] = useState<string>('all');
  const [successFilter, setSuccessFilter] = useState<'all' | 'success' | 'failure'>('all');
  const [startDate, setStartDate] = useState('');
  const [endDate, setEndDate] = useState('');
  const [selectedLog, setSelectedLog] = useState<Schemas['MailLogItemDto'] | null>(null);
  const [cleanupOpen, setCleanupOpen] = useState(false);
  const t = useT();

  const logsQuery = useQuery({
    queryKey: [
      'admin',
      'mail-logs',
      page,
      keyword.trim(),
      templateFilter,
      successFilter,
      startDate,
      endDate,
    ],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getMailLog', {
          params: {
            path: adminPathParams(),
            query: {
              current: page,
              page_size: 15,
              keyword: keyword.trim() || undefined,
              template_name: templateFilter === 'all' ? undefined : templateFilter,
              success:
                successFilter === 'all' ? undefined : successFilter === 'success',
              start: startDate ? boundary(startDate) : undefined,
              end: endDate ? boundary(endDate, true) : undefined,
            },
          },
        }),
      ),
  });

  const columns = useMemo<ColumnDef<Schemas['MailLogItemDto']>[]>(
    () => [
      {
        accessorKey: 'created_at',
        header: t('mailLogs.k001'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('mailLogs.k002'),
        cell: ({ row }) => <span className="text-xs font-medium">{row.original.email}</span>,
      },
      {
        accessorKey: 'subject',
        header: t('mailLogs.k003'),
        cell: ({ row }) => (
          <span className="block max-w-64 truncate text-xs text-secondary">
            {row.original.subject}
          </span>
        ),
      },
      {
        accessorKey: 'template_name',
        header: t('mailLogs.k004'),
        cell: ({ row }) => (
          <span className="font-mono text-xs text-secondary">{row.original.template_name}</span>
        ),
      },
      {
        id: 'result',
        header: t('mailLogs.k005'),
        cell: ({ row }) => <ResultBadge success={row.original.success} />,
      },
      {
        accessorKey: 'error',
        header: t('mailLogs.k006'),
        cell: ({ row }) => (
          <span className="block max-w-64 truncate text-xs text-secondary">
            {row.original.error ?? '—'}
          </span>
        ),
      },
    ],
    [t],
  );

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('mailLogs.k007')}</h1>
        <p className="text-xs text-secondary">{t('mailLogs.k012')}</p>
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <div className="w-72">
          <Input
            aria-label={t('mailLogs.k008')}
            placeholder={t('mailLogs.k008')}
            value={keyword}
            onChange={(e) => {
              setKeyword(e.target.value);
              setPage(1);
            }}
          />
        </div>
        <Select
          className="w-40"
          aria-label={t('mailLogs.k004')}
          value={templateFilter}
          onChange={(e) => {
            setTemplateFilter(e.target.value);
            setPage(1);
          }}
        >
          <option value="all">{t('mailLogs.k016')}</option>
          {TEMPLATE_OPTIONS.map((tpl) => (
            <option key={tpl} value={tpl}>
              {tpl}
            </option>
          ))}
        </Select>
        <Select
          className="w-36"
          aria-label={t('mailLogs.k005')}
          value={successFilter}
          onChange={(e) => {
            setSuccessFilter(e.target.value as 'all' | 'success' | 'failure');
            setPage(1);
          }}
        >
          <option value="all">{t('mailLogs.k009')}</option>
          <option value="success">{t('mailLogs.k010')}</option>
          <option value="failure">{t('mailLogs.k011')}</option>
        </Select>
        <label className="flex items-center gap-2 text-xs text-secondary">
          {t('mailLogs.k014')}
          <input
            type="date"
            className="rounded-lg border border-border bg-background px-2 py-1.5 text-sm text-foreground"
            value={startDate}
            onChange={(e) => {
              setStartDate(e.target.value);
              setPage(1);
            }}
          />
        </label>
        <label className="flex items-center gap-2 text-xs text-secondary">
          {t('mailLogs.k015')}
          <input
            type="date"
            className="rounded-lg border border-border bg-background px-2 py-1.5 text-sm text-foreground"
            value={endDate}
            onChange={(e) => {
              setEndDate(e.target.value);
              setPage(1);
            }}
          />
        </label>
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

      {/* Manual mail-log cleanup: presets + custom date, preview first. */}
      <LogCleanupDialog
        open={cleanupOpen}
        onClose={() => setCleanupOpen(false)}
        logName={t('mailLogs.k007')}
        allowCustomBefore
        cleanup={async (range: LogCleanupRange, dryRun: boolean, before?: string) =>
          unwrapEnvelope(
            await apiClient.POST('/api/v2/{secure_path}/system/cleanupMailLogs', {
              params: { path: adminPathParams() },
              body: { range, dry_run: dryRun, before: before ?? null },
            }),
          )
        }
        onDeleted={() => {
          if (page === 1) void logsQuery.refetch();
          else setPage(1);
        }}
      />

      {/* Mail-log detail drawer */}
      <DetailDrawer
        open={selectedLog !== null}
        onClose={() => setSelectedLog(null)}
        title={selectedLog ? `${t('mailLogs.k013')} #${selectedLog.id}` : ''}
      >
        {selectedLog && (
          <>
            <DetailField label={t('mailLogs.k002')}>
              <span className="font-medium">{selectedLog.email}</span>
            </DetailField>
            <DetailField label={t('mailLogs.k003')}>
              <span className="text-xs">{selectedLog.subject}</span>
            </DetailField>
            <DetailField label={t('mailLogs.k004')}>
              <span className="font-mono text-xs">{selectedLog.template_name}</span>
            </DetailField>
            <DetailField label={t('mailLogs.k005')}>
              <ResultBadge success={selectedLog.success} />
            </DetailField>
            <DetailField label={t('mailLogs.k006')}>
              <span className="text-xs">{selectedLog.error ?? '—'}</span>
            </DetailField>
            <DetailField label={t('mailLogs.k001')}>
              <span className="text-xs">{formatDateTime(selectedLog.created_at)}</span>
            </DetailField>
          </>
        )}
      </DetailDrawer>
    </div>
  );
}
