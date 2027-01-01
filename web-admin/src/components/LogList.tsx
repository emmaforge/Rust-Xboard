import { useState, type ReactNode } from 'react';
import { useT } from '@/i18n';
import { LogCleanupDialog, type LogCleanupDialogProps } from './LogCleanupDialog';
import { Button } from './ui/button';
import { DataTable, type ColumnDef } from './ui/data-table';
import { Input, Select } from './ui/input';

type ResultFilter = 'all' | 'success' | 'failure';

interface LogListProps<T extends { success: boolean }> {
  title: string;
  description: string;
  labels: [string, string, string, string, string];
  page: number;
  setPage: (page: number) => void;
  keyword: string;
  setKeyword: (text: string) => void;
  filter: ResultFilter;
  setFilter: (filter: ResultFilter) => void;
  query: {
    data?: { data: T[]; total: number };
    isError: boolean;
    isLoading: boolean;
    isFetching: boolean;
    refetch: () => Promise<unknown>;
  };
  columns: ColumnDef<T>[];
  onSelect: (item: T) => void;
  stats: ReactNode;
  templates?: ReactNode;
  dates?: ReactNode;
  cleanup: LogCleanupDialogProps['cleanup'];
  children: ReactNode;
}

export function LogList<T extends { success: boolean }>({
  title, description, labels, page, setPage, keyword, setKeyword, filter, setFilter,
  query, columns, onSelect, stats, templates, dates, cleanup, children,
}: LogListProps<T>) {
  const t = useT();
  const [cleanupOpen, setCleanupOpen] = useState(false);
  const [result, placeholder, all, success, failure] = labels;
  const rows = query.data?.data ?? [];
  const total = query.data?.total;
  const count = rows.filter(row => row.success).length;
  const pageSuccess = query.data ? count : '—';
  const pageFailure = query.data ? rows.length - count : '—';

  return (
    <div className="space-y-5">
      <div>
        <div className="flex flex-wrap items-center gap-2.5">
          <h1 className="text-xl font-semibold text-foreground">{title}</h1>
          <span className="inline-flex items-center rounded-lg bg-subtle/75 px-2 py-0.5 text-xs font-semibold text-secondary tabular-nums">{total ?? '—'}</span>
        </div>
        <p className="text-xs text-secondary">{description}</p>
      </div>

      <div className="flex flex-wrap items-baseline gap-x-5 gap-y-2 text-xs text-secondary tabular-nums">
        <span>{result}</span>
        <span>{success} <strong className="text-sm text-success">{pageSuccess}</strong></span>
        <span>{failure} <strong className="text-sm text-danger">{pageFailure}</strong></span>
        {stats}
      </div>
      <div className="flex flex-wrap items-end gap-2.5 rounded-xl border border-border bg-surface p-3">
        <Input className="flex-auto sm:w-56" aria-label={placeholder} placeholder={placeholder} value={keyword} onChange={e => {
          setKeyword(e.target.value);
          setPage(1);
        }} />
        {templates}
        <Select className="sm:w-36" value={filter} aria-label={result} onChange={e => {
          setFilter(e.target.value as ResultFilter);
          setPage(1);
        }}>
          <option value="all">{all}</option>
          <option value="success">{success}</option>
          <option value="failure">{failure}</option>
        </Select>
        {dates}
        <Button type="button" variant="outline" className="w-full sm:w-auto" onClick={() => setCleanupOpen(true)}>
          {t('logCleanup.k001')}
        </Button>
      </div>
      {query.isError && (
        <div role="alert" className="flex items-center justify-between gap-3 text-danger">
          {t('common.loadFailed')}
          <Button variant="outline" disabled={query.isFetching} onClick={() => void query.refetch()}>
            {t('login.k027')}
          </Button>
        </div>
      )}
      {(!query.isError || query.data) && (
        <DataTable
          columns={columns}
          data={rows}
          isLoading={query.isLoading}
          onRowClick={onSelect}
          pagination={{ page, pageSize: 15, total: total ?? 0, onPageChange: setPage }}
        />
      )}
      <LogCleanupDialog
        open={cleanupOpen}
        onClose={() => setCleanupOpen(false)}
        logName={title}
        allowCustomBefore={Boolean(dates)}
        cleanup={cleanup}
        onDeleted={() => {
          if (page === 1) void query.refetch();
          else setPage(1);
        }}
      />
      {children}
    </div>
  );
}
