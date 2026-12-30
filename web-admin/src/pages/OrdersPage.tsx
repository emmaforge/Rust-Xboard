import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Eye, Plus, Search, XCircle } from 'lucide-react';
import { type FormEvent, useEffect, useMemo, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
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
  5: 'orders.k051',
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
  const [armedAction, setArmedAction] = useState<string | null>(null);
  // Round-8 C8-P2-2: armed confirm expires (a stale armed row
  // must not fire on a much later click).
  useEffect(() => {
    if (!armedAction) return;
    const timer = setTimeout(() => setArmedAction(null), 5000);
    return () => clearTimeout(timer);
  }, [armedAction]);

  const [detailId, setDetailId] = useState<number | null>(null);
  const [assignOpen, setAssignOpen] = useState(false);
  const [assignEmail, setAssignEmail] = useState('');
  const [assignPlanId, setAssignPlanId] = useState('');
  const [assignPeriod, setAssignPeriod] = useState('month_price');
  const [assignTotalYuan, setAssignTotalYuan] = useState('0');
  // C16-P2-4 (`round16_dialog_session`): each assign dialog
  // opening is a session; an old success cannot close a new one.
  const assignSessionRef = useRef(0);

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
    mutationFn: async (_session: number) => {
      // Round-8 C8-P1-4: never silently coerce bad/negative input
      // to a free (0) assignment.
      const cents = parseYuanToCents(assignTotalYuan);
      if (cents === null || cents < 0 || !assignPlanId || !assignEmail.trim()) {
        throw new ApiRequestError(t('orders.k014'));
      }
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
    onSuccess: (tradeNo, session) => {
      if (assignSessionRef.current === session) setAssignOpen(false);
      invalidate();
      toast.success(t('orders.k044', { v0: tradeNo }));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('orders.k014')),
  });

  const handleAssignSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (assignMutation.isPending || !assignEmail.trim() || !assignPlanId) return;
    assignMutation.mutate(assignSessionRef.current);
  };

  const columns = useMemo<ColumnDef<Schemas['AdminOrderItemDto']>[]>(
    () => [
      {
        accessorKey: 'trade_no',
        header: t('orders.k015'),
        cell: ({ row }) => (
          <span className="font-mono text-sm font-semibold text-foreground">
            {row.original.trade_no}
          </span>
        ),
      },
      {
        accessorKey: 'user_id',
        header: t('orders.k016'),
        cell: ({ row }) =>
          row.original.user_email ? (
            <div className="text-sm">
              <span className="font-semibold text-foreground">{row.original.user_email}</span>
              <span className="mt-0.5 block font-mono text-[13px] font-medium text-secondary">
                #{row.original.user_id}
              </span>
            </div>
          ) : (
            <span className="font-mono text-sm font-medium">#{row.original.user_id}</span>
          ),
      },
      {
        id: 'plan',
        header: t('orders.k017'),
        cell: ({ row }) => (
          <div className="text-sm">
            <span className="font-semibold text-foreground">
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
          <span className="text-base font-[750] text-foreground tabular-nums">
            {formatCents(row.original.total_amount)}
          </span>
        ),
      },
      {
        accessorKey: 'commission_balance',
        header: t('orders.k019'),
        cell: ({ row }) =>
          row.original.commission_balance > 0 ? (
            <div className="flex flex-wrap items-center gap-2 text-sm">
              <span className="text-success font-medium">
                {formatCents(row.original.commission_balance)}
              </span>
              {row.original.status === 3 && row.original.commission_status === 0 && (
                <button
                  type="button"
                  disabled={updateCommissionMutation.isPending}
                  onClick={() => {
                    if (updateCommissionMutation.isPending) return;
                    updateCommissionMutation.mutate({
                      tradeNo: row.original.trade_no,
                      status: 1,
                    });
                  }}
                  className="inline-flex min-h-11 items-center rounded-full bg-brand-soft px-3 text-[13px] font-semibold text-brand hover:underline cursor-pointer"
                >
                  {t('orders.k047')}
                </button>
              )}
            </div>
          ) : (
            <span className="text-sm font-medium text-secondary">—</span>
          ),
      },
      {
        accessorKey: 'status',
        header: t('common.status'),
        cell: ({ row }) => (
          <span
            className={cn(
              'inline-flex min-h-8 items-center rounded-full px-3 text-[13px] font-semibold',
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
          <span className="text-sm font-medium text-secondary tabular-nums">{formatDateTime(row.original.created_at)}</span>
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
              className="h-11 w-11"
              onClick={() => setDetailId(row.original.id)}
              title={t('orders.k021')}
            >
              <Eye className="h-4.5 w-4.5" />
            </Button>
            {row.original.status === 0 && (
              <>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  className="h-11 w-11"
                  disabled={markPaidMutation.isPending || cancelMutation.isPending}
                  onClick={() => { const k = `paid-${row.original.trade_no}`; if (armedAction === k) { setArmedAction(null); markPaidMutation.mutate(row.original.trade_no); } else setArmedAction(k); }}
                  title={t('orders.k022')}
                >
                  <CheckCircle2 className="h-4.5 w-4.5 text-success" />
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  className="h-11 w-11"
                  disabled={markPaidMutation.isPending || cancelMutation.isPending}
                  onClick={() => { const k = `cancel-${row.original.trade_no}`; if (armedAction === k) { setArmedAction(null); cancelMutation.mutate(row.original.trade_no); } else setArmedAction(k); }}
                  title={t('orders.k023')}
                >
                  <XCircle className="h-4.5 w-4.5 text-danger" />
                </Button>
              </>
            )}
          </div>
        ),
      },
    ],
    [armedAction, cancelMutation, markPaidMutation, updateCommissionMutation],
  );

  const pageOrders = ordersQuery.data?.data ?? [];
  const pageLedger = [
    { label: t('orders.k024'), value: String(ordersQuery.data?.total ?? 0) },
    { label: `${t('orders.k001')} (${t('operator.thisPage')})`, value: String(pageOrders.filter((o) => o.status === 0).length) },
    { label: `${t('orders.k004')} (${t('operator.thisPage')})`, value: String(pageOrders.filter((o) => o.status === 3).length) },
    {
      label: t('operator.completedAmount'),
      value: formatCents(pageOrders.filter((o) => o.status === 3).reduce((sum, o) => sum + o.total_amount, 0)),
    },
  ];
  const pageCount = Math.max(1, Math.ceil((ordersQuery.data?.total ?? 0) / 15));

  return (
    <div className="space-y-6">
      <PageHero
        title={t('orders.k024')}
        description={t('orders.k046')}
        statValue={ordersQuery.data?.total ?? 0}
        statLabel={t('orders.k024')}
        actions={
          <Button type="button" disabled={assignMutation.isPending} onClick={() => { if (assignMutation.isPending) return; assignSessionRef.current += 1; setAssignOpen(true); }}>
            <Plus className="h-4 w-4" />
            <span>{t('orders.k025')}</span>
          </Button>
        }
      />

      {/* Ledger summary (this page only) + filters, one account-book panel */}
      <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
        <div className="grid grid-cols-2 divide-border max-lg:gap-px lg:grid-cols-4 lg:divide-x">
          {pageLedger.map((cell, i) => (
            <div key={cell.label} className={`px-6 py-6 ${i === 3 ? 'bg-subtle/45' : ''}`}>
              <p className="font-display text-[2rem] leading-none font-[750] tracking-[-0.02em] text-foreground tabular-nums">
                {cell.value}
              </p>
              <p className="mt-2 text-sm font-semibold text-secondary">{cell.label}</p>
            </div>
          ))}
        </div>
        <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border px-5 py-4">
          <p className="text-sm font-semibold text-secondary tabular-nums">
            {t('dataTable.k002')} {ordersQuery.data?.total ?? 0}{' '}
            {t('dataTable.k003', { v0: page, v1: pageCount })}
          </p>
          <div className="flex flex-wrap items-center gap-2.5">
            <div className="relative w-72 max-w-full">
              <Search className="pointer-events-none absolute top-1/2 left-3.5 h-4.5 w-4.5 -translate-y-1/2 text-secondary" />
              <Input
                placeholder={t('orders.k026')}
                value={tradeNoSearch}
                onChange={(e) => {
                  setTradeNoSearch(e.target.value);
                  setPage(1);
                }}
                className="min-h-11 pl-10 font-mono text-sm"
              />
            </div>
            <Select
              className="min-h-11 w-40"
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
              <option value="5">{t('orders.k051')}</option>
            </Select>
            <label className="inline-flex min-h-11 cursor-pointer items-center gap-2.5 rounded-xl border border-border px-3.5 text-sm font-semibold">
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
        </div>
      </section>

      {armedAction && <p role="alert" className="text-sm font-semibold text-warning">{t('operator.confirmAgain')}</p>}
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
              <div className="grid grid-cols-2 gap-x-5 gap-y-5 rounded-[1.25rem] border border-border bg-surface p-5">
                <div className="col-span-2 -m-5 mb-0 rounded-t-[1.25rem] bg-foreground px-5 py-6 text-background">
                  <span className="text-sm font-semibold opacity-75">{t('orders.k031')}</span>
                  <p className="mt-1 font-display text-4xl leading-none font-[750] tracking-[-0.02em]">
                    {formatCents(detailQuery.data.total_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-sm font-semibold text-secondary">{t('orders.k032')}</span>
                  <p className="mt-0.5 font-medium text-foreground">
                    {t(ORDER_STATUS_LABELS[detailQuery.data.status])}
                  </p>
                </div>
                <div>
                  <span className="text-sm font-semibold text-secondary">{t('orders.k033')}</span>
                  <p className="mt-0.5 text-foreground">
                    {formatCents(detailQuery.data.discount_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-sm font-semibold text-secondary">{t('orders.k034')}</span>
                  <p className="mt-0.5 text-foreground">
                    {formatCents(detailQuery.data.balance_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-sm font-semibold text-secondary">{t('orders.k035')}</span>
                  <p className="mt-0.5 text-foreground">
                    {formatCents(detailQuery.data.surplus_amount)}
                  </p>
                </div>
                <div>
                  <span className="text-sm font-semibold text-secondary">{t('orders.k049')}</span>
                  <p className="mt-0.5 break-all text-foreground">
                    {detailQuery.data.user_email ?? '—'}
                    <span className="ml-1 font-mono text-[13px] font-medium text-secondary">
                      #{detailQuery.data.user_id}
                    </span>
                  </p>
                </div>
                {(detailQuery.data.invite_user as { email?: string } | null)?.email ? (
                  <div>
                    <span className="text-sm font-semibold text-secondary">{t('orders.k050')}</span>
                    <p className="mt-0.5 break-all text-foreground">
                      {(detailQuery.data.invite_user as { email?: string }).email}
                    </p>
                  </div>
                ) : null}
                <div>
                  <span className="text-sm font-semibold text-secondary">{t('orders.k036')}</span>
                  <p className="mt-1 font-mono text-sm font-medium break-all text-foreground">
                    {detailQuery.data.callback_no ?? '—'}
                  </p>
                </div>
              </div>
            </div>
          )}
        </DrawerContent>
      </Dialog>

      {/* Manual Assign Order Modal */}
      <Dialog open={assignOpen} onOpenChange={(o) => { if (!o && assignMutation.isPending) return; if (!o) assignSessionRef.current += 1; setAssignOpen(o); }}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('orders.k037')}</DialogTitle>
            <DialogDescription>{t('orders.k038')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleAssignSubmit} className="space-y-4">
            {/* C16-P2-3 (`round16_dialog_input_disable`) */}
            <fieldset disabled={assignMutation.isPending} className="space-y-4 min-w-0">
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
              <Button type="button" variant="outline" disabled={assignMutation.isPending} onClick={() => { if (!assignMutation.isPending) { assignSessionRef.current += 1; setAssignOpen(false); } }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={assignMutation.isPending}>
                {t('orders.k045')}
              </Button>
            </div>
            </fieldset>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
