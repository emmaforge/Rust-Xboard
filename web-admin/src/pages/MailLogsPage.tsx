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

const TEMPLATE_OPTIONS = ['verify', 'notify', 'remindExpire', 'remindTraffic', 'mailLogin'] as const;

/** `YYYY-MM-DD` -> ISO of local midnight converted to UTC (start of that day, inclusive). */
function dateToStartIso(date: string): string {
  // No `Z` suffix: `YYYY-MM-DDTHH:mm:ss` parses as LOCAL time, and
  // `toISOString()` converts it to UTC — the same convention
  // `LogCleanupDialog` uses for `before`. (Previously this used UTC
  // midnight, which skewed day boundaries by the local offset.)
  return new Date(`${date}T00:00:00+08:00`).toISOString().replace(/\.\d{3}Z$/, 'Z');
}

/** `YYYY-MM-DD` -> ISO of local midnight of the NEXT day, converted to UTC (end is exclusive). */
function dateToEndIso(date: string): string {
  const d = new Date(new Date(`${date}T00:00:00+08:00`).getTime() + 86400 * 1000);
  return d.toISOString().replace(/\.\d{3}Z$/, 'Z');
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
              start: startDate ? dateToStartIso(startDate) : undefined,
              end: endDate ? dateToEndIso(endDate) : undefined,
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
          <span className="text-sm text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        accessorKey: 'email',
        header: t('mailLogs.k002'),
        cell: ({ row }) => <span className="text-sm font-medium">{row.original.email}</span>,
      },
      {
        accessorKey: 'subject',
        header: t('mailLogs.k003'),
        cell: ({ row }) => (
          <span className="block max-w-64 truncate text-sm text-secondary">
            {row.original.subject}
          </span>
        ),
      },
      {
        accessorKey: 'template_name',
        header: t('mailLogs.k004'),
        cell: ({ row }) => (
          <span className="font-mono text-sm text-secondary">{row.original.template_name}</span>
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
          <span className="block max-w-64 truncate text-sm text-secondary">
            {row.original.error ?? '—'}
          </span>
        ),
      },
    ],
    [],
  );

  const rows = logsQuery.data?.data ?? [];
  const pageSuccess = rows.filter((r) => r.success).length;
  const pageFailure = rows.length - pageSuccess;
  const pageTemplates = new Set(rows.map((r) => r.template_name)).size;

  return (
    <div className="space-y-6">
      <PageHero
        title={t('mailLogs.k007')}
        description={t('mailLogs.k012')}
        statValue={logsQuery.data?.total ?? '—'}
        statLabel={t('mailLogs.k007')}
      />

      <div className="grid items-start gap-5 lg:grid-cols-[300px_minmax(0,1fr)]">
        {/* Post-room rail: delivery tally for the loaded page, then filters */}
        <aside className="space-y-5 lg:sticky lg:top-24">
          <div className="xb-hero-stat overflow-hidden rounded-[1.25rem] p-6">
            <p className="xb-hero-stat-label text-sm font-semibold">{t('mailLogs.k005')}</p>
            <div className="mt-4 grid grid-cols-2 divide-x divide-white/15">
              <div className="pr-4">
                <div className="font-display text-4xl font-[750] tabular-nums">{pageSuccess}</div>
                <div className="xb-hero-stat-label mt-1 text-sm">{t('mailLogs.k010')}</div>
              </div>
              <div className="pl-4">
                <div className="font-display text-4xl font-[750] tabular-nums">{pageFailure}</div>
                <div className="xb-hero-stat-label mt-1 text-sm">{t('mailLogs.k011')}</div>
              </div>
            </div>
            <div className="mt-6 flex items-baseline justify-between border-t border-white/15 pt-4">
              <span className="xb-hero-stat-label text-sm">{t('mailLogs.k004')}</span>
              <span className="font-display text-2xl font-[750] tabular-nums">{pageTemplates}</span>
            </div>
            <div className="mt-3 flex items-baseline justify-between gap-3">
              <span className="xb-hero-stat-label shrink-0 text-sm">{t('mailLogs.k001')}</span>
              <span className="truncate text-[0.9375rem] font-semibold tabular-nums">
                {rows[0] ? formatDateTime(rows[0].created_at) : '—'}
              </span>
            </div>
          </div>

          <div className="space-y-3 rounded-[1.25rem] border border-border bg-surface p-5">
        <div>
          <Input
            placeholder={t('mailLogs.k008')}
            value={keyword}
            onChange={(e) => {
              setKeyword(e.target.value);
              setPage(1);
            }}
          />
        </div>
        <Select
          className="w-full"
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
          className="w-full"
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
        <label className="flex flex-col gap-1.5 text-sm font-semibold text-secondary">
          {t('mailLogs.k014')}
          <input
            type="date"
            className="min-h-11 w-full rounded-lg border border-border bg-background px-3 py-2 text-[0.9375rem] text-foreground"
            value={startDate}
            onChange={(e) => {
              setStartDate(e.target.value);
              setPage(1);
            }}
          />
        </label>
        <label className="flex flex-col gap-1.5 text-sm font-semibold text-secondary">
          {t('mailLogs.k015')}
          <input
            type="date"
            className="min-h-11 w-full rounded-lg border border-border bg-background px-3 py-2 text-[0.9375rem] text-foreground"
            value={endDate}
            onChange={(e) => {
              setEndDate(e.target.value);
              setPage(1);
            }}
          />
        </label>
        <Button type="button" variant="outline" className="w-full" onClick={() => setCleanupOpen(true)}>
          {t('logCleanup.k001')}
        </Button>
          </div>
        </aside>

        <div className="min-w-0 space-y-4">
          <div className="xb-section-rule">
            <h2>{t('mailLogs.k007')}</h2>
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
          setPage(1);
          void logsQuery.refetch();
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
              <span className="text-sm">{selectedLog.subject}</span>
            </DetailField>
            <DetailField label={t('mailLogs.k004')}>
              <span className="font-mono text-sm">{selectedLog.template_name}</span>
            </DetailField>
            <DetailField label={t('mailLogs.k005')}>
              <ResultBadge success={selectedLog.success} />
            </DetailField>
            <DetailField label={t('mailLogs.k006')}>
              <span className="text-sm">{selectedLog.error ?? '—'}</span>
            </DetailField>
            <DetailField label={t('mailLogs.k001')}>
              <span className="text-sm">{formatDateTime(selectedLog.created_at)}</span>
            </DetailField>
          </>
        )}
      </DetailDrawer>
    </div>
  );
}
