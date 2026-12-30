import { useSearch } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { useEffect, useMemo, useState } from 'react';
import { adminPathParams, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
import { PageHero } from '@/components/layout/PageHero';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { DetailDrawer, DetailField, ResultBadge } from '@/components/ui/detail-drawer';
import { Input, Select } from '@/components/ui/input';
import { formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { t } from '@/i18n';

function formatDurationMs(ms: number): string {
  if (ms < 1000) return `${ms}ms`;
  const secs = ms / 1000;
  if (secs < 60) return `${secs.toFixed(secs < 10 ? 1 : 0)}s`;
  const mins = Math.floor(secs / 60);
  const rest = Math.round(secs % 60);
  return `${mins}m ${rest}s`;
}

type TabKey = 'audit' | 'runs';

export function SystemLogsPage() {
  // Route full path is `/admin/system/logs`: the admin layout route has
  // id `admin` (pathless) and the router mounts everything under the
  // secure-path basepath.
  const search = useSearch({ from: '/admin/system/logs' });
  const [tab, setTab] = useState<TabKey>(search.tab === 'runs' ? 'runs' : 'audit');

  const [auditPage, setAuditPage] = useState(1);
  const [auditKeyword, setAuditKeyword] = useState('');
  const [selectedAudit, setSelectedAudit] = useState<Schemas['AuditLogItemDto'] | null>(null);

  const [runPage, setRunPage] = useState(1);
  const [runKeyword, setRunKeyword] = useState('');
  const [runSuccessFilter, setRunSuccessFilter] = useState<'all' | 'success' | 'failure'>(
    search.success === true ? 'success' : search.success === false ? 'failure' : 'all',
  );
  const [selectedRun, setSelectedRun] = useState<Schemas['JobRunLogItemDto'] | null>(null);
  const [cleanupOpen, setCleanupOpen] = useState(false);

  // The dialog cleans whichever tab is active: audit logs or job-run logs.
  async function cleanupLogs(range: LogCleanupRange, dryRun: boolean) {
    const path =
      tab === 'audit'
        ? '/api/v2/{secure_path}/system/cleanupAuditLogs'
        : '/api/v2/{secure_path}/system/cleanupJobRunLogs';
    return unwrapEnvelope(
      await apiClient.POST(path, {
        params: { path: adminPathParams() },
        body: { range, dry_run: dryRun },
      }),
    );
  }

  // Deep links (e.g. dashboard queue cards) open the runs tab with a
  // preset success/failure filter.
  useEffect(() => {
    if (search.tab === 'runs') {
      setTab('runs');
      if (search.success === true) setRunSuccessFilter('success');
      if (search.success === false) setRunSuccessFilter('failure');
    }
  }, [search.tab, search.success]);

  const auditQuery = useQuery({
    queryKey: ['admin', 'audit-logs', auditPage, auditKeyword.trim()],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getAuditLog', {
          params: {
            path: adminPathParams(),
            query: {
              current: auditPage,
              page_size: 15,
              keyword: auditKeyword.trim() || undefined,
            },
          },
        }),
      ),
  });

  const runQuery = useQuery({
    queryKey: ['admin', 'job-run-logs', runPage, runKeyword.trim(), runSuccessFilter],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getJobRunLog', {
          params: {
            path: adminPathParams(),
            query: {
              current: runPage,
              page_size: 15,
              keyword: runKeyword.trim() || undefined,
              success:
                runSuccessFilter === 'all' ? undefined : runSuccessFilter === 'success',
            },
          },
        }),
      ),
  });

  const auditColumns = useMemo<ColumnDef<Schemas['AuditLogItemDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => <span className="font-mono text-sm">#{row.original.id}</span>,
      },
      {
        id: 'admin',
        header: t('systemLogs.k001'),
        cell: ({ row }) => (
          <span className="text-sm font-medium">
            {row.original.admin?.email ?? `#${row.original.admin_id}`}
          </span>
        ),
      },
      {
        accessorKey: 'action',
        header: t('systemLogs.k002'),
        cell: ({ row }) => (
          <span className="rounded bg-brand-soft px-2 py-0.5 font-mono text-sm text-brand">
            {row.original.action}
          </span>
        ),
      },
      {
        accessorKey: 'uri',
        header: t('systemLogs.k003'),
        cell: ({ row }) => (
          <span className="font-mono text-sm text-secondary">{row.original.uri}</span>
        ),
      },
      {
        accessorKey: 'ip',
        header: t('systemLogs.k004'),
        cell: ({ row }) => (
          <span className="font-mono text-sm text-secondary">{row.original.ip ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'created_at',
        header: t('systemLogs.k005'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
    ],
    [],
  );

  const runColumns = useMemo<ColumnDef<Schemas['JobRunLogItemDto']>[]>(
    () => [
      {
        accessorKey: 'started_at',
        header: t('jobRuns.k001'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">
            {formatDateTime(row.original.started_at)}
          </span>
        ),
      },
      {
        accessorKey: 'queue',
        header: t('jobRuns.k002'),
        cell: ({ row }) => (
          <span className="font-mono text-sm text-secondary">{row.original.queue}</span>
        ),
      },
      {
        accessorKey: 'job_name',
        header: t('jobRuns.k003'),
        cell: ({ row }) => (
          <span className="rounded bg-brand-soft px-2 py-0.5 font-mono text-sm text-brand">
            {row.original.job_name}
          </span>
        ),
      },
      {
        id: 'result',
        header: t('jobRuns.k004'),
        cell: ({ row }) => <ResultBadge success={row.original.success} />,
      },
      {
        accessorKey: 'duration_ms',
        header: t('jobRuns.k005'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary tabular-nums">
            {formatDurationMs(row.original.duration_ms)}
          </span>
        ),
      },
      {
        accessorKey: 'error',
        header: t('jobRuns.k006'),
        cell: ({ row }) => (
          <span className="line-clamp-1 max-w-72 text-sm text-secondary">
            {row.original.error ?? '—'}
          </span>
        ),
      },
    ],
    [],
  );

  const runEmptyText =
    runSuccessFilter === 'failure'
      ? t('jobRuns.k015')
      : runSuccessFilter === 'success'
        ? t('jobRuns.k016')
        : t('common.noRecords');

  const activeTotal =
    tab === 'audit' ? (auditQuery.data?.total ?? 0) : (runQuery.data?.total ?? 0);

  return (
    <div className="space-y-6">
      <PageHero
        title={t('systemLogs.k006')}
        description={t('systemLogs.k008')}
        statValue={activeTotal}
        statLabel={tab === 'audit' ? t('systemLogs.k009') : t('jobRuns.k007')}
      />

      <div className="grid items-start gap-5 lg:grid-cols-[280px_minmax(0,1fr)]">
        {/* Ledger rail: the two streams as tall ink-rail entries with totals */}
        <aside className="xb-hero-stat overflow-hidden rounded-[1.25rem] p-3 lg:sticky lg:top-24">
      <div className="flex flex-col gap-1">
        <button
          type="button"
          onClick={() => setTab('audit')}
          className={cn(
            'flex min-h-14 w-full items-center justify-between gap-3 rounded-xl px-4 py-3 text-left text-[0.9375rem] font-semibold transition-colors cursor-pointer',
            tab === 'audit'
              ? 'bg-ink text-ink-fg'
              : 'text-foreground hover:bg-subtle',
          )}
        >
          <span>{t('systemLogs.k009')}</span>
          <span className="font-display text-xl font-[750] tabular-nums">
            {auditQuery.data?.total ?? 0}
          </span>
        </button>
        <button
          type="button"
          onClick={() => setTab('runs')}
          className={cn(
            'flex min-h-14 w-full items-center justify-between gap-3 rounded-xl px-4 py-3 text-left text-[0.9375rem] font-semibold transition-colors cursor-pointer',
            tab === 'runs'
              ? 'bg-ink text-ink-fg'
              : 'text-foreground hover:bg-subtle',
          )}
        >
          <span>{t('jobRuns.k007')}</span>
          <span className="font-display text-xl font-[750] tabular-nums">
            {runQuery.data?.total ?? 0}
          </span>
        </button>
      </div>
        </aside>

        <div className="min-w-0 space-y-4">

      {tab === 'audit' ? (
        <>
          <div className="flex flex-wrap items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
            <div className="min-w-56 flex-1">
              <Input
                placeholder={t('systemLogs.k007')}
                value={auditKeyword}
                onChange={(e) => {
                  setAuditKeyword(e.target.value);
                  setAuditPage(1);
                }}
              />
            </div>
            <Button type="button" variant="outline" onClick={() => setCleanupOpen(true)}>
              {t('logCleanup.k001')}
            </Button>
          </div>

          <DataTable
            columns={auditColumns}
            data={auditQuery.data?.data ?? []}
            isLoading={auditQuery.isLoading}
            onRowClick={setSelectedAudit}
            pagination={{
              page: auditPage,
              pageSize: 15,
              total: auditQuery.data?.total ?? 0,
              onPageChange: setAuditPage,
            }}
          />
        </>
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-3 rounded-[1.25rem] border border-border bg-surface p-4">
            <div className="min-w-56 flex-1">
              <Input
                placeholder={t('jobRuns.k008')}
                value={runKeyword}
                onChange={(e) => {
                  setRunKeyword(e.target.value);
                  setRunPage(1);
                }}
              />
            </div>
            <Select
              className="w-36"
              value={runSuccessFilter}
              onChange={(e) => {
                setRunSuccessFilter(e.target.value as 'all' | 'success' | 'failure');
                setRunPage(1);
              }}
            >
              <option value="all">{t('jobRuns.k009')}</option>
              <option value="success">{t('jobRuns.k010')}</option>
              <option value="failure">{t('jobRuns.k011')}</option>
            </Select>
            <Button type="button" variant="outline" onClick={() => setCleanupOpen(true)}>
              {t('logCleanup.k001')}
            </Button>
          </div>

          <DataTable
            columns={runColumns}
            data={runQuery.data?.data ?? []}
            isLoading={runQuery.isLoading}
            emptyText={runEmptyText}
            onRowClick={setSelectedRun}
            pagination={{
              page: runPage,
              pageSize: 15,
              total: runQuery.data?.total ?? 0,
              onPageChange: setRunPage,
            }}
          />
        </>
      )}
        </div>
      </div>

      {/* Manual log cleanup: cleans the active tab (audit / job runs). */}
      <LogCleanupDialog
        open={cleanupOpen}
        onClose={() => setCleanupOpen(false)}
        logName={tab === 'audit' ? t('systemLogs.k009') : t('jobRuns.k007')}
        cleanup={cleanupLogs}
        onDeleted={() => {
          if (tab === 'audit') {
            setAuditPage(1);
            void auditQuery.refetch();
          } else {
            setRunPage(1);
            void runQuery.refetch();
          }
        }}
      />

      {/* Audit-log detail drawer */}
      <DetailDrawer
        open={selectedAudit !== null}
        onClose={() => setSelectedAudit(null)}
        title={selectedAudit ? `${t('systemLogs.k010')} #${selectedAudit.id}` : ''}
      >
        {selectedAudit && (
          <>
            <DetailField label={t('systemLogs.k001')}>
              <span className="font-medium">
                {selectedAudit.admin?.email ?? `#${selectedAudit.admin_id}`}
              </span>
            </DetailField>
            <DetailField label={t('systemLogs.k002')}>
              <span className="rounded bg-brand-soft px-2 py-0.5 font-mono text-sm text-brand">
                {selectedAudit.action}
              </span>
            </DetailField>
            <DetailField label={t('systemLogs.k011')}>
              <span className="font-mono text-sm">{selectedAudit.method}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k003')}>
              <span className="break-all font-mono text-sm">{selectedAudit.uri}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k004')}>
              <span className="font-mono text-sm">{selectedAudit.ip ?? '—'}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k005')}>
              <span className="text-sm">{formatDateTime(selectedAudit.created_at)}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k012')}>
              {selectedAudit.request_data === null ||
              selectedAudit.request_data === undefined ? (
                <span className="text-sm text-secondary">—</span>
              ) : (
                <pre className="max-h-96 overflow-auto rounded-xl border border-border bg-subtle/50 p-3 font-mono text-sm whitespace-pre-wrap break-all">
                  {JSON.stringify(selectedAudit.request_data, null, 2)}
                </pre>
              )}
            </DetailField>
          </>
        )}
      </DetailDrawer>

      {/* Job-run detail drawer — the full error message, never truncated */}
      <DetailDrawer
        open={selectedRun !== null}
        onClose={() => setSelectedRun(null)}
        title={selectedRun ? `${selectedRun.job_name} #${selectedRun.id}` : ''}
      >
        {selectedRun && (
          <>
            <DetailField label={t('jobRuns.k004')}>
              <ResultBadge success={selectedRun.success} />
            </DetailField>
            <DetailField label={t('jobRuns.k002')}>
              <span className="font-mono text-sm">{selectedRun.queue}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k005')}>
              <span className="text-sm tabular-nums">
                {formatDurationMs(selectedRun.duration_ms)}
              </span>
            </DetailField>
            <DetailField label={t('jobRuns.k012')}>
              <span className="text-sm tabular-nums">{selectedRun.attempts}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k013')}>
              <span className="text-sm">{formatDateTime(selectedRun.started_at)}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k014')}>
              <span className="text-sm">{formatDateTime(selectedRun.finished_at)}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k006')}>
              {selectedRun.error ? (
                <pre className="max-h-96 overflow-auto rounded-xl border border-border bg-subtle/50 p-3 font-mono text-sm whitespace-pre-wrap break-all">
                  {selectedRun.error}
                </pre>
              ) : (
                <span className="text-sm text-secondary">—</span>
              )}
            </DetailField>
          </>
        )}
      </DetailDrawer>
    </div>
  );
}
