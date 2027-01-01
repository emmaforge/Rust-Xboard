import {
  type ColumnDef as TanStackColumnDef,
  createSortedRowModel,
  flexRender,
  type OnChangeFn,
  type RowData,
  type RowSelectionState,
  rowSelectionFeature,
  rowSortingFeature,
  type SortingState,
  sortFns,
  tableFeatures,
  useTable,
} from '@tanstack/react-table';
import { ArrowDown, ArrowUp, ArrowUpDown, ChevronLeft, ChevronRight } from 'lucide-react';
import { useState } from 'react';
import { Button } from '@/components/ui/button';
import { cn } from '@/lib/utils';
import { t } from '@/i18n';

const dataTableFeatures = tableFeatures({
  rowSortingFeature,
  rowSelectionFeature,
  sortedRowModel: createSortedRowModel(),
  sortFns,
});

export type DataTableFeatures = typeof dataTableFeatures;

/** Per-column DataTable options carried in TanStack's `meta` slot. */
export interface DataTableColumnMeta {
  /**
   * Pin the column to the right edge like the original admin's
   * `columnPinning: { right: ["actions"] }`: the cell sticks to the right
   * while the table scrolls horizontally, with a 1px divider on its left.
   */
  pinnedRight?: boolean;
}

/** TanStack's `ColumnMeta` is an empty interface in table-core v9, so the
 * meta slot is read through this narrow cast instead of augmentation. */
function columnMeta(meta: unknown): DataTableColumnMeta | undefined {
  return meta as DataTableColumnMeta | undefined;
}

export type ColumnDef<TData extends RowData, TValue = unknown> = TanStackColumnDef<
  DataTableFeatures,
  TData,
  TValue
>;
export type { OnChangeFn, RowSelectionState, SortingState };

export interface ServerPaginationProps {
  page: number;
  pageSize: number;
  total: number;
  onPageChange: (nextPage: number) => void;
}

interface DataTableProps<TData extends RowData> {
  columns: ColumnDef<TData>[];
  data: TData[];
  isLoading?: boolean;
  emptyText?: string;
  getRowId?: (originalRow: TData, index: number) => string;
  rowSelection?: RowSelectionState;
  onRowSelectionChange?: OnChangeFn<RowSelectionState>;
  sorting?: SortingState;
  onSortingChange?: OnChangeFn<SortingState>;
  manualSorting?: boolean;
  pagination?: ServerPaginationProps;
  /** When set, rows become clickable (pointer cursor + hover) and invoke this with the row data. */
  onRowClick?: (row: TData) => void;
}

export function DataTable<TData extends RowData>({
  columns,
  data,
  isLoading = false,
  emptyText = t('common.noRecords'),
  getRowId,
  rowSelection,
  onRowSelectionChange,
  sorting: controlledSorting,
  onSortingChange,
  manualSorting = false,
  pagination,
  onRowClick,
}: DataTableProps<TData>) {
  const [internalSorting, setInternalSorting] = useState<SortingState>([]);
  const sorting = controlledSorting ?? internalSorting;

  const table = useTable({
    features: dataTableFeatures,
    data,
    columns,
    state: {
      sorting,
      ...(rowSelection !== undefined ? { rowSelection } : {}),
    },
    getRowId,
    enableRowSelection: rowSelection !== undefined,
    onRowSelectionChange,
    onSortingChange: onSortingChange ?? setInternalSorting,
    manualSorting,
  });

  const totalPages = pagination
    ? Math.max(1, Math.ceil(pagination.total / Math.max(1, pagination.pageSize)))
    : 1;

  return (
    <div className="xb-surface overflow-hidden rounded-2xl">
      <div className="overflow-x-auto">
        <table className="w-full text-left text-sm">
          <thead>
            {table.getHeaderGroups().map((headerGroup) => (
              <tr
                key={headerGroup.id}
                className="border-b border-border bg-subtle/50 text-xs font-medium text-secondary"
              >
                {headerGroup.headers.map((header) => {
                  const canSort = header.column.getCanSort();
                  const sorted = header.column.getIsSorted();
                  const pinnedRight =
                    columnMeta(header.column.columnDef.meta)?.pinnedRight === true;
                  return (
                    <th
                      key={header.id}
                      scope="col"
                      aria-sort={sorted === 'asc' ? 'ascending' : sorted === 'desc' ? 'descending' : undefined}
                      className={cn(
                        'px-4 py-3.5 whitespace-nowrap',
                        pinnedRight &&
                          'sticky right-0 z-20 w-[68px] min-w-[68px] border-l border-border bg-surface',
                      )}
                    >
                      {header.isPlaceholder ? null : canSort ? (
                        <button
                          type="button"
                          onClick={header.column.getToggleSortingHandler()}
                          className="inline-flex items-center gap-1 hover:text-foreground transition-colors duration-150 cursor-pointer"
                        >
                          <span>
                            {flexRender(header.column.columnDef.header, header.getContext())}
                          </span>
                          {sorted === 'asc' ? (
                            <ArrowUp aria-hidden="true" className="h-3.5 w-3.5 text-brand" />
                          ) : sorted === 'desc' ? (
                            <ArrowDown aria-hidden="true" className="h-3.5 w-3.5 text-brand" />
                          ) : (
                            <ArrowUpDown aria-hidden="true" className="h-3.5 w-3.5 opacity-40" />
                          )}
                        </button>
                      ) : (
                        flexRender(header.column.columnDef.header, header.getContext())
                      )}
                    </th>
                  );
                })}
              </tr>
            ))}
          </thead>
          <tbody className="divide-y divide-border/75 tabular-nums">
            {isLoading ? (
              <tr>
                <td
                  colSpan={columns.length}
                  className="px-4 py-12 text-center text-sm text-secondary"
                >
                  {t('dataTable.k001')}
                </td>
              </tr>
            ) : table.getRowModel().rows.length === 0 ? (
              <tr>
                <td
                  colSpan={columns.length}
                  className="px-4 py-12 text-center text-sm text-secondary"
                >
                  {emptyText}
                </td>
              </tr>
            ) : (
              table.getRowModel().rows.map((row) => (
                <tr
                  key={row.id}
                  onClick={onRowClick ? (e) => { if (!(e.target as HTMLElement).closest('button,input,a,select,textarea,label')) onRowClick(row.original); } : undefined}
                  className={cn(
                    'hover:bg-subtle/35 transition-colors duration-150',
                    row.getIsSelected() && 'bg-brand-soft/60',
                    onRowClick && 'cursor-pointer',
                  )}
                >
                  {row.getAllCells().map((cell) => (
                    <td
                      key={cell.id}
                      className={cn(
                        'px-4 py-3.5 align-middle',
                        columnMeta(cell.column.columnDef.meta)?.pinnedRight === true &&
                          'sticky right-0 z-20 w-[68px] min-w-[68px] border-l border-border bg-surface',
                      )}
                    >
                      {flexRender(cell.column.columnDef.cell, cell.getContext())}
                    </td>
                  ))}
                </tr>
              ))
            )}
          </tbody>
        </table>
      </div>

      {pagination && (
        <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border/80 bg-subtle/25 px-4 py-3 text-xs text-secondary tabular-nums">
          <span>
            {t('dataTable.k002')}{' '}
            <strong className="font-semibold text-foreground">{pagination.total}</strong>{' '}
            {t('dataTable.k003', { v0: pagination.page, v1: totalPages })}
          </span>
          <div className="flex items-center gap-1.5">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={pagination.page <= 1}
              onClick={() => pagination.onPageChange(pagination.page - 1)}
            >
              <ChevronLeft className="h-3.5 w-3.5" />
              <span>{t('common.prevPage')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={pagination.page >= totalPages}
              onClick={() => pagination.onPageChange(pagination.page + 1)}
            >
              <span>{t('common.nextPage')}</span>
              <ChevronRight className="h-3.5 w-3.5" />
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
