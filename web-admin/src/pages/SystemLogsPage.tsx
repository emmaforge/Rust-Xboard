import { useSearch } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { useEffect, useMemo, useRef, useState } from 'react';
import { adminPathParams, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { LoadError } from '@/components/LoadError';
import { LogCleanupDialog, type LogCleanupRange } from '@/components/LogCleanupDialog';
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
  const detailTrigger = useRef<HTMLButtonElement | null>(null);

  function restoreDetailFocus(event: Event) {
    const trigger = detailTrigger.current;
    detailTrigger.current = null;
    if (trigger?.isConnected) {
      event.preventDefault();
      trigger.focus();
    }
  }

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
        cell: ({ row }) => (
          <button
            type="button"
            className="rounded px-1 py-0.5 font-mono text-xs underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand"
            aria-label={`${t('systemLogs.k010')} #${row.original.id}`}
            onClick={(event) => {
              detailTrigger.current = event.currentTarget;
              setSelectedAudit(row.original);
            }}
          >
            #{row.original.id}
          </button>
        ),
      },
      {
        id: 'admin',
        header: t('systemLogs.k001'),
        cell: ({ row }) => (
          <span className="text-xs font-medium">
            {row.original.admin?.email ?? `#${row.original.admin_id}`}
          </span>
        ),
      },
      {
        accessorKey: 'action',
        header: t('systemLogs.k002'),
        cell: ({ row }) => (
          <span className="rounded bg-brand-soft px-2 py-0.5 font-mono text-xs text-brand">
            {row.original.action}
          </span>
        ),
      },
      {
        accessorKey: 'uri',
        header: t('systemLogs.k003'),
        cell: ({ row }) => (
          <span className="font-mono text-xs text-secondary">{row.original.uri}</span>
        ),
      },
      {
        accessorKey: 'ip',
        header: t('systemLogs.k004'),
        cell: ({ row }) => (
          <span className="font-mono text-xs text-secondary">{row.original.ip ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'created_at',
        header: t('systemLogs.k005'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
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
          <span className="text-xs text-secondary">
            {formatDateTime(row.original.started_at)}
          </span>
        ),
      },
      {
        accessorKey: 'queue',
        header: t('jobRuns.k002'),
        cell: ({ row }) => (
          <span className="font-mono text-xs text-secondary">{row.original.queue}</span>
        ),
      },
      {
        accessorKey: 'job_name',
        header: t('jobRuns.k003'),
        cell: ({ row }) => (
          <button
            type="button"
            className="rounded bg-brand-soft px-2 py-0.5 text-left font-mono text-xs text-brand underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand"
            aria-label={`${row.original.job_name} #${row.original.id}`}
            onClick={(event) => {
              detailTrigger.current = event.currentTarget;
              setSelectedRun(row.original);
            }}
          >
            {row.original.job_name}
          </button>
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
          <span className="text-xs text-secondary tabular-nums">
            {formatDurationMs(row.original.duration_ms)}
          </span>
        ),
      },
      {
        accessorKey: 'error',
        header: t('jobRuns.k006'),
        cell: ({ row }) => (
          <span className="line-clamp-1 max-w-72 text-xs text-secondary">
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

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('systemLogs.k006')}</h1>
        <p className="text-xs text-secondary">{t('systemLogs.k008')}</p>
      </div>

      <div className="flex gap-1 rounded-xl border border-border bg-subtle/50 p-1 w-fit" role="group" aria-label={t('systemLogs.k006')}>
        <button
          type="button"
          aria-pressed={tab === 'audit'}
          onClick={() => setTab('audit')}
          className={cn(
            'rounded-lg px-3 py-1.5 text-xs font-medium transition-colors cursor-pointer',
            tab === 'audit'
              ? 'bg-surface text-foreground shadow-sm'
              : 'text-secondary hover:text-foreground',
          )}
        >
          {t('systemLogs.k009')}
        </button>
        <button
          type="button"
          aria-pressed={tab === 'runs'}
          onClick={() => setTab('runs')}
          className={cn(
            'rounded-lg px-3 py-1.5 text-xs font-medium transition-colors cursor-pointer',
            tab === 'runs'
              ? 'bg-surface text-foreground shadow-sm'
              : 'text-secondary hover:text-foreground',
          )}
        >
          {t('jobRuns.k007')}
        </button>
      </div>

      {tab === 'audit' ? (
        <>
          <div className="flex flex-wrap items-center gap-3">
            <div className="w-72">
              <Input
                aria-label={t('systemLogs.k007')}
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

          {auditQuery.isError && <LoadError query={auditQuery} />}
          {(!auditQuery.isError || auditQuery.data) && (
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
          )}
        </>
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-3">
            <div className="w-72">
              <Input
                aria-label={t('jobRuns.k008')}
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
              aria-label={t('jobRuns.k004')}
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

          {runQuery.isError && <LoadError query={runQuery} />}
          {(!runQuery.isError || runQuery.data) && (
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
          )}
        </>
      )}

      {/* Manual log cleanup: cleans the active tab (audit / job runs). */}
      <LogCleanupDialog
        open={cleanupOpen}
        onClose={() => setCleanupOpen(false)}
        logName={tab === 'audit' ? t('systemLogs.k009') : t('jobRuns.k007')}
        cleanup={cleanupLogs}
        onDeleted={() => {
          if (tab === 'audit') {
            if (auditPage === 1) void auditQuery.refetch();
            else setAuditPage(1);
          } else {
            if (runPage === 1) void runQuery.refetch();
            else setRunPage(1);
          }
        }}
      />

      {/* Audit-log detail drawer */}
      <DetailDrawer
        open={selectedAudit !== null}
        onClose={() => setSelectedAudit(null)}
        onCloseAutoFocus={restoreDetailFocus}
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
              <span className="rounded bg-brand-soft px-2 py-0.5 font-mono text-xs text-brand">
                {selectedAudit.action}
              </span>
            </DetailField>
            <DetailField label={t('systemLogs.k011')}>
              <span className="font-mono text-xs">{selectedAudit.method}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k003')}>
              <span className="break-all font-mono text-xs">{selectedAudit.uri}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k004')}>
              <span className="font-mono text-xs">{selectedAudit.ip ?? '—'}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k005')}>
              <span className="text-xs">{formatDateTime(selectedAudit.created_at)}</span>
            </DetailField>
            <DetailField label={t('systemLogs.k012')}>
              {selectedAudit.request_data === null ||
              selectedAudit.request_data === undefined ? (
                <span className="text-xs text-muted">—</span>
              ) : (
                <pre className="max-h-96 overflow-auto rounded-xl border border-border bg-subtle/50 p-3 font-mono text-xs whitespace-pre-wrap break-all">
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
        onCloseAutoFocus={restoreDetailFocus}
        title={selectedRun ? `${selectedRun.job_name} #${selectedRun.id}` : ''}
      >
        {selectedRun && (
          <>
            <DetailField label={t('jobRuns.k004')}>
              <ResultBadge success={selectedRun.success} />
            </DetailField>
            <DetailField label={t('jobRuns.k002')}>
              <span className="font-mono text-xs">{selectedRun.queue}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k005')}>
              <span className="text-xs tabular-nums">
                {formatDurationMs(selectedRun.duration_ms)}
              </span>
            </DetailField>
            <DetailField label={t('jobRuns.k012')}>
              <span className="text-xs tabular-nums">{selectedRun.attempts}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k013')}>
              <span className="text-xs">{formatDateTime(selectedRun.started_at)}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k014')}>
              <span className="text-xs">{formatDateTime(selectedRun.finished_at)}</span>
            </DetailField>
            <DetailField label={t('jobRuns.k006')}>
              {selectedRun.error ? (
                <pre className="max-h-96 overflow-auto rounded-xl border border-border bg-subtle/50 p-3 font-mono text-xs whitespace-pre-wrap break-all">
                  {selectedRun.error}
                </pre>
              ) : (
                <span className="text-xs text-muted">—</span>
              )}
            </DetailField>
          </>
        )}
      </DetailDrawer>
    </div>
  );
}
