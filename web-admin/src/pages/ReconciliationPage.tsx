import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Scale } from 'lucide-react';
import { useMemo, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { Select } from '@/components/ui/input';
import { formatCents, formatDateTime } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

const STATUS_LABELS: Record<string, string> = {
  pending_refund: 'reconciliation.k004',
  refunded: 'reconciliation.k005',
  confirmed: 'reconciliation.k006',
};

/** Minimal reconciliation list + handling (audit #13): rows written by the
 *  amount-mismatch and dead-lettered-PROCESSING paths finally have a place
 *  to be reviewed and closed (refunded = money returned, confirmed =
 *  verified legitimate payment to keep). */
export function ReconciliationPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [page, setPage] = useState(1);
  const [statusFilter, setStatusFilter] = useState<string>('ALL');

  const listQuery = useQuery({
    queryKey: ['admin', 'reconciliation', page, statusFilter],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/reconciliation/fetch', {
          params: { path: adminPathParams() },
          body: {
            current: page,
            page_size: 15,
            status: statusFilter === 'ALL' ? null : statusFilter,
          },
        }),
      ),
  });

  const updateMutation = useMutation({
    mutationFn: async ({ id, status }: { id: number; status: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/reconciliation/update', {
          params: { path: adminPathParams() },
          body: { id, status },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'reconciliation'] });
      toast.success(t('reconciliation.k016'));
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('reconciliation.k017')),
  });

  const columns = useMemo<ColumnDef<Schemas['PaymentReconciliationDto']>[]>(
    () => [
      {
        accessorKey: 'trade_no',
        header: t('reconciliation.k007'),
        cell: ({ row }) => (
          <div className="text-xs">
            <span className="font-mono font-medium text-foreground">{row.original.trade_no}</span>
            <div className="text-secondary">
              {t('reconciliation.k018')}:{' '}
              <span className="font-mono">{row.original.callback_no}</span>
            </div>
          </div>
        ),
      },
      {
        accessorKey: 'user_id',
        header: t('reconciliation.k008'),
        cell: ({ row }) => <span className="font-mono text-xs">#{row.original.user_id}</span>,
      },
      {
        accessorKey: 'reason',
        header: t('reconciliation.k009'),
        cell: ({ row }) => (
          <div className="text-xs">
            <span className="font-medium text-foreground">{row.original.reason}</span>
            {row.original.notes && (
              <div className="max-w-72 truncate text-secondary" title={row.original.notes}>
                {row.original.notes}
              </div>
            )}
          </div>
        ),
      },
      {
        accessorKey: 'paid_amount',
        header: t('reconciliation.k010'),
        cell: ({ row }) => (
          <span className="font-semibold text-foreground">
            {formatCents(row.original.paid_amount)}
          </span>
        ),
      },
      {
        accessorKey: 'status',
        header: t('reconciliation.k011'),
        cell: ({ row }) => (
          <span className="rounded-full bg-subtle px-2 py-0.5 text-[11px] text-muted">
            {STATUS_LABELS[row.original.status]
              ? t(STATUS_LABELS[row.original.status])
              : row.original.status}
          </span>
        ),
      },
      {
        accessorKey: 'created_at',
        header: t('reconciliation.k012'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('reconciliation.k013'),
        cell: ({ row }) =>
          row.original.status === 'pending_refund' ? (
            <div className="flex flex-wrap gap-1.5">
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={updateMutation.isPending}
                onClick={() =>
                  updateMutation.mutate({ id: row.original.id, status: 'refunded' })
                }
              >
                <CheckCircle2 className="h-3.5 w-3.5" />
                <span>{t('reconciliation.k014')}</span>
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={updateMutation.isPending}
                onClick={() =>
                  updateMutation.mutate({ id: row.original.id, status: 'confirmed' })
                }
              >
                <Scale className="h-3.5 w-3.5" />
                <span>{t('reconciliation.k015')}</span>
              </Button>
            </div>
          ) : (
            <span className="text-xs text-secondary">—</span>
          ),
      },
    ],
    [updateMutation],
  );

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('reconciliation.k001')}</h1>
        <p className="text-xs text-secondary">{t('reconciliation.k002')}</p>
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <Select
          className="w-36"
          value={statusFilter}
          onChange={(e) => {
            setStatusFilter(e.target.value);
            setPage(1);
          }}
        >
          <option value="ALL">{t('reconciliation.k003')}</option>
          <option value="pending_refund">{t('reconciliation.k004')}</option>
          <option value="refunded">{t('reconciliation.k005')}</option>
          <option value="confirmed">{t('reconciliation.k006')}</option>
        </Select>
      </div>

      <DataTable
        columns={columns}
        data={listQuery.data?.data ?? []}
        isLoading={listQuery.isLoading}
        pagination={{
          page,
          pageSize: 15,
          total: listQuery.data?.total ?? 0,
          onPageChange: setPage,
        }}
      />
    </div>
  );
}
