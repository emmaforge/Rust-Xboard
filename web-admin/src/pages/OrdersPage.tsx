import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Eye, Plus, Search, XCircle } from 'lucide-react';
import { type FormEvent, useMemo, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/controls';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Select } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import {
  formatCents,
  formatDateTime,
  PLAN_PERIOD_KEYS,
  parseYuanToCents,
  planPeriodLabel,
} from '@/lib/format';
import { cn } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

const ORDER_STATUS_LABELS: Record<number, string> = {
  0: 'orders.k001',
  1: 'orders.k002',
  2: 'orders.k003',
  3: 'orders.k004',
  4: 'orders.k005',
};

const ORDER_TYPE_LABELS: Record<number, string> = {
  1: 'orders.k006',
  2: 'orders.k007',
  3: 'orders.k008',
  4: 'orders.k009',
  5: 'orders.k048',
};

export function OrdersPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [page, setPage] = useState(1);
  const [tradeNoSearch, setTradeNoSearch] = useState('');
  const [statusFilter, setStatusFilter] = useState<string>('ALL');
  const [commissionOnly, setCommissionOnly] = useState(false);

  const [detailId, setDetailId] = useState<number | null>(null);
  const [assignOpen, setAssignOpen] = useState(false);
  const [assignEmail, setAssignEmail] = useState('');
  const [assignPlanId, setAssignPlanId] = useState('');
  const [assignPeriod, setAssignPeriod] = useState('month_price');
  const [assignTotalYuan, setAssignTotalYuan] = useState('0');

  const filters = useMemo(() => {
    const arr: Schemas['FilterItem'][] = [];
    if (tradeNoSearch.trim()) {
      arr.push({ id: 'trade_no', value: tradeNoSearch.trim() });
    }
    if (statusFilter !== 'ALL') {
      arr.push({ id: 'status', value: Number.parseInt(statusFilter, 10) });
    }
    return arr;
  }, [statusFilter, tradeNoSearch]);

  const ordersQuery = useQuery({
    queryKey: ['admin', 'orders', page, filters, commissionOnly],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/fetch', {
          params: { path: adminPathParams() },
          body: {
            current: page,
            page_size: 15,
            is_commission: commissionOnly ? true : null,
            filter: filters,
            sort: [{ id: 'created_at', desc: true }],
          },
        }),
      ),
  });

  const detailQuery = useQuery({
    queryKey: ['admin', 'order-detail', detailId],
    queryFn: async () => {
      if (detailId === null) throw new ApiRequestError('No order');
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/detail', {
          params: { path: adminPathParams() },
          body: { id: detailId },
        }),
      );
    },
    enabled: detailId !== null,
  });

  const plansQuery = useQuery({
    queryKey: ['admin', 'plans'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plan/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'orders'] });
  };

  const markPaidMutation = useMutation({
    mutationFn: async (tradeNo: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/paid', {
          params: { path: adminPathParams() },
          body: { trade_no: tradeNo },
        }),
      ),
    // The endpoint answers `data: boolean` — `false` means the order was
    // not actually settled (e.g. its status changed concurrently). Never
    // toast "marked paid" on a `false`.
    onSuccess: (ok) => {
      invalidate();
      if (ok) {
        toast.success(t('orders.k010'));
      } else {
        toast.error(t('orders.k011'));
      }
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('orders.k011')),
  });

  const cancelMutation = useMutation({
    mutationFn: async (tradeNo: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/cancel', {
          params: { path: adminPathParams() },
          body: { trade_no: tradeNo },
        }),
      ),
    onSuccess: () => {
      invalidate();
      toast.success(t('orders.k012'));
    },
  });

  const updateCommissionMutation = useMutation({
    mutationFn: async ({ tradeNo, status }: { tradeNo: string; status: number }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/update', {
          params: { path: adminPathParams() },
          body: { trade_no: tradeNo, commission_status: status },
        }),
      ),
    onSuccess: () => {
      invalidate();
      toast.success(t('orders.k013'));
    },
  });

  const assignMutation = useMutation({
    mutationFn: async () => {
      const cents = parseYuanToCents(assignTotalYuan) ?? 0;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/assign', {
          params: { path: adminPathParams() },
          body: {
            email: assignEmail.trim(),
            plan_id: Number.parseInt(assignPlanId, 10),
            period: assignPeriod,
            total_amount: cents,
          },
        }),
      );
    },
    onSuccess: (tradeNo) => {
      setAssignOpen(false);
      invalidate();
      toast.success(t('orders.k044', { v0: tradeNo }));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('orders.k014')),
  });

  const handleAssignSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!assignEmail.trim() || !assignPlanId) return;
    assignMutation.mutate();
  };

  const columns = useMemo<ColumnDef<Schemas['AdminOrderItemDto']>[]>(
    () => [
      {
        accessorKey: 'trade_no',
        header: t('orders.k015'),
        cell: ({ row }) => (
          <span className="font-mono text-xs font-medium text-foreground">
            {row.original.trade_no}
          </span>
        ),
      },
      {
        accessorKey: 'user_id',
        header: t('orders.k016'),
        cell: ({ row }) =>
          row.original.user_email ? (
            <div className="text-xs">
              <span className="font-medium text-foreground">{row.original.user_email}</span>
              <span className="block font-mono text-[11px] text-secondary">
                #{row.original.user_id}
              </span>
            </div>
          ) : (
            <span className="font-mono text-xs">#{row.original.user_id}</span>
          ),
      },
      {
        id: 'plan',
        header: t('orders.k017'),
        cell: ({ row }) => (
          <div className="text-xs">
            <span className="font-medium text-foreground">
              {row.original.type === 5
                ? t('orders.k048')
                : (row.original.plan?.name ?? `#${row.original.plan_id}`)}
            </span>
            <span className="ml-1.5 text-secondary">
              (
              {row.original.type === 5
                ? '—'
                : planPeriodLabel(row.original.period)}{' '}
              ·{' '}
              {ORDER_TYPE_LABELS[row.original.type]
                ? t(ORDER_TYPE_LABELS[row.original.type])
                : row.original.type})
            </span>
          </div>
        ),
      },
      {
        accessorKey: 'total_amount',
        header: t('orders.k018'),
        cell: ({ row }) => (
          <span className="font-semibold text-foreground">
            {formatCents(row.original.total_amount)}
          </span>
        ),
      },
      {
        accessorKey: 'commission_balance',
        header: t('orders.k019'),
        cell: ({ row }) =>
          row.original.commission_balance > 0 ? (
            <div className="flex items-center gap-1.5 text-xs">
              <span className="text-success font-medium">
                {formatCents(row.original.commission_balance)}
              </span>
              {row.original.status === 3 && row.original.commission_status === 0 && (
                <button
                  type="button"
                  onClick={() =>
                    updateCommissionMutation.mutate({
                      tradeNo: row.original.trade_no,
                      status: 1,
                    })
                  }
                  className="rounded bg-brand-soft px-1.5 py-0.5 text-[10px] text-brand hover:underline cursor-pointer"
                >
                  {t('orders.k047')}
                </button>
              )}
            </div>
          ) : (
            <span className="text-xs text-muted">—</span>
          ),
      },
      {
        accessorKey: 'status',
        header: t('common.status'),
        cell: ({ row }) => (
          <span
            className={cn(
              'inline-flex rounded px-2 py-0.5 text-xs font-medium',
              row.original.status === 3
                ? 'bg-success/15 text-success'
                : row.original.status === 0
                  ? 'bg-warning/15 text-warning'
                  : 'bg-subtle text-secondary',
            )}
          >
            {ORDER_STATUS_LABELS[row.original.status]
              ? t(ORDER_STATUS_LABELS[row.original.status])
              : row.original.status}
          </span>
        ),
      },
      {
        accessorKey: 'created_at',
        header: t('orders.k020'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <div className="inline-flex items-center gap-1">
            <Button
              type="button"
              variant="ghost"
              size="icon"
              onClick={() => setDetailId(row.original.id)}
              title={t('orders.k021')}
            >
              <Eye className="h-3.5 w-3.5" />
            </Button>
            {row.original.status === 0 && (
              <>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  onClick={() => markPaidMutation.mutate(row.original.trade_no)}
                  title={t('orders.k022')}
                >
                  <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  onClick={() => cancelMutation.mutate(row.original.trade_no)}
                  title={t('orders.k023')}
                >
                  <XCircle className="h-3.5 w-3.5 text-danger" />
                </Button>
              </>
            )}
          </div>
        ),
      },
    ],
    [cancelMutation, markPaidMutation, updateCommissionMutation],
  );

  return (
    <div className="space-y-5">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('orders.k024')}</h1>
          <p className="text-xs text-secondary">
            {t('orders.k046')}
          </p>
        </div>

        <Button type="button" onClick={() => setAssignOpen(true)}>
          <Plus className="h-4 w-4" />
          <span>{t('orders.k025')}</span>
        </Button>
      </div>

      {/* Filters */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2">
          <div className="relative w-64">
            <Search className="pointer-events-none absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2 text-muted" />
            <Input
              placeholder={t('orders.k026')}
              value={tradeNoSearch}
              onChange={(e) => {
                setTradeNoSearch(e.target.value);
                setPage(1);
              }}
              className="pl-9 font-mono text-xs"
            />
          </div>

          <Select
            className="w-36"
            value={statusFilter}
            onChange={(e) => {
              setStatusFilter(e.target.value);
              setPage(1);
            }}
          >
            <option value="ALL">{t('orders.k027')}</option>
            <option value="0">{t('orders.k001')}</option>
            <option value="1">{t('orders.k002')}</option>
            <option value="3">{t('orders.k004')}</option>
            <option value="2">{t('orders.k003')}</option>
          </Select>
        </div>

        <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
          <Switch
            checked={commissionOnly}
            onCheckedChange={(v) => {
              setCommissionOnly(v);
              setPage(1);
            }}
          />
          <span>{t('orders.k028')}</span>
        </label>
      </div>

      <DataTable
        columns={columns}
        data={ordersQuery.data?.data ?? []}
        isLoading={ordersQuery.isLoading}
        pagination={{
          page,
          pageSize: 15,
          total: ordersQuery.data?.total ?? 0,
          onPageChange: setPage,
        }}
      />

      {/* Order Detail Drawer */}
      <Dialog
        open={detailId !== null}
        onOpenChange={(open) => {
          if (!open) setDetailId(null);
        }}
      >
        <DrawerContent className="max-w-lg">
          <DialogHeader>
            <DialogTitle>{t('orders.k029')}</DialogTitle>
            <DialogDescription className="font-mono">
              {detailQuery.data?.trade_no ?? ''}
            </DialogDescription>
          </DialogHeader>

          {detailQuery.isLoading || !detailQuery.data ? (
            <p className="py-6 text-sm text-secondary">{t('orders.k030')}</p>
          ) : (
            <div className="mt-5 space-y-4 text-sm tabular-nums">
              <div className="grid grid-cols-2 gap-3 rounded-xl border border-border bg-subtle/30 p-4">
                <div>
                  <span className="text-xs text-secondary">{t('orders.k031')}</span>
                  <p className="mt-0.5 text-lg font-semibold text-foreground">
                    {formatCents(detailQuery.data.total_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.k032')}</span>
                  <p className="mt-0.5 font-medium text-foreground">
                    {t(ORDER_STATUS_LABELS[detailQuery.data.status])}
                  </p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.k033')}</span>
                  <p className="mt-0.5 text-foreground">
                    {formatCents(detailQuery.data.discount_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.k034')}</span>
                  <p className="mt-0.5 text-foreground">
                    {formatCents(detailQuery.data.balance_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.k035')}</span>
                  <p className="mt-0.5 text-foreground">
                    {formatCents(detailQuery.data.surplus_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.k049')}</span>
                  <p className="mt-0.5 break-all text-foreground">
                    {detailQuery.data.user_email ?? '—'}
                    <span className="ml-1 font-mono text-[11px] text-secondary">
                      #{detailQuery.data.user_id}
                    </span>
                  </p>
                </div>
                {(detailQuery.data.invite_user as { email?: string } | null)?.email ? (
                  <div>
                    <span className="text-xs text-secondary">{t('orders.k050')}</span>
                    <p className="mt-0.5 break-all text-foreground">
                      {(detailQuery.data.invite_user as { email?: string }).email}
                    </p>
                  </div>
                ) : null}
                <div>
                  <span className="text-xs text-secondary">{t('orders.k036')}</span>
                  <p className="mt-0.5 font-mono text-xs text-foreground">
                    {detailQuery.data.callback_no ?? '—'}
                  </p>
                </div>
              </div>
            </div>
          )}
        </DrawerContent>
      </Dialog>

      {/* Manual Assign Order Modal */}
      <Dialog open={assignOpen} onOpenChange={setAssignOpen}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('orders.k037')}</DialogTitle>
            <DialogDescription>{t('orders.k038')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleAssignSubmit} className="space-y-4">
            <div className="space-y-1.5">
              <Label>{t('orders.k039')}</Label>
              <Input
                type="email"
                required
                placeholder="user@example.com"
                value={assignEmail}
                onChange={(e) => setAssignEmail(e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label>{t('orders.k040')}</Label>
              <Select
                required
                value={assignPlanId}
                onChange={(e) => setAssignPlanId(e.target.value)}
              >
                <option value="">{t('orders.k041')}</option>
                {(plansQuery.data ?? []).map((p) => (
                  <option key={p.id} value={String(p.id)}>
                    {p.name}
                  </option>
                ))}
              </Select>
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label>{t('orders.k042')}</Label>
                <Select value={assignPeriod} onChange={(e) => setAssignPeriod(e.target.value)}>
                  {PLAN_PERIOD_KEYS.map((k) => (
                    <option key={k} value={k}>
                      {planPeriodLabel(k)}
                    </option>
                  ))}
                </Select>
              </div>

              <div className="space-y-1.5">
                <Label>{t('orders.k043')}</Label>
                <Input
                  inputMode="decimal"
                  value={assignTotalYuan}
                  onChange={(e) => setAssignTotalYuan(e.target.value)}
                />
              </div>
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setAssignOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={assignMutation.isPending}>
                {t('orders.k045')}
              </Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
