import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Eye, Plus, Search, XCircle } from 'lucide-react';
import { type FormEvent, useEffect, useId, useMemo, useRef, useState } from 'react';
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
  planPeriodLabel,
} from '@/lib/format';
import { cn } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { useT } from '@/i18n';

import { assignOrder, ORDER_STATUS_LABELS, ORDER_TYPE_LABELS, refreshOrders } from '@/api/orders';
import { LoadError } from '@/components/LoadError';

type Order = Schemas['AdminOrderItemDto'];
const ORDER_PAGE_SIZE = 15;
const successLabels = { paid: 'orders.k010', cancel: 'orders.k012', update: 'orders.k013' };
type Action = keyof typeof successLabels;

export function OrdersPage() {
  const t = useT();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [page, setPage] = useState(1);
  const [tradeNoSearch, setTradeNoSearch] = useState('');
  const [statusFilter, setStatusFilter] = useState<string>('ALL');
  const [commissionOnly, setCommissionOnly] = useState(false);
  const [armedAction, setArmedAction] = useState<{ key: string; until: number } | null>(null);
  useEffect(() => setArmedAction(null), [page, tradeNoSearch, statusFilter, commissionOnly]);
  useEffect(() => {
    if (!armedAction) return;
    const timer = setTimeout(() => setArmedAction(null), 5000);
    return () => clearTimeout(timer);
  }, [armedAction]);

  const [selected, setSelected] = useState<Order | null>(null);
  const detailTriggerId = useRef<string>(null);
  const assignTrigger = useRef<HTMLButtonElement>(null);
  const filterInput = useRef<HTMLInputElement>(null);
  const assignFieldId = useId();
  const detailIdPrefix = useId();
  const actionBusy = useRef(false);
  const assignBusy = useRef(false);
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
            page_size: ORDER_PAGE_SIZE,
            is_commission: commissionOnly ? true : null,
            filter: filters,
            sort: [{ id: 'created_at', desc: true }],
          },
        }),
      ),
  });

  const detailQuery = useQuery({
    queryKey: ['admin', 'order-detail', selected?.id, selected?.trade_no],
    queryFn: async () => {
      if (!selected) throw new ApiRequestError('No order');
      const detail = unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/detail', {
          params: { path: adminPathParams() },
          body: { id: selected.id },
        }),
      );
      if (detail.id !== selected.id || detail.trade_no !== selected.trade_no) {
        throw new ApiRequestError(t('common.loadFailed'));
      }
      return detail;
    },
    enabled: !!selected,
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

  const finishAction = async (busy: { current: boolean }) => {
    try {
      await refreshOrders(queryClient);
    } finally {
      busy.current = false;
    }
  };

  const actionMutation = useMutation({
    mutationFn: async ({ action, tradeNo }: { action: Action; tradeNo: string }) => {
      const params = { path: adminPathParams() };
      const body = { trade_no: tradeNo };
      const ok = action === 'update'
        ? unwrapEnvelope(await apiClient.POST('/api/v2/{secure_path}/order/update', {
            params, body: { ...body, commission_status: 1 },
          }))
        : unwrapEnvelope(await apiClient.POST(`/api/v2/{secure_path}/order/${action}`, { params, body }));
      if (ok !== true) throw new ApiRequestError(t('orders.k011'));
    },
    onSuccess: (_, { action }) => toast.success(t(successLabels[action])),
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('orders.k011')),
    onSettled: () => finishAction(actionBusy),
  });

  const act = (action: Action, order: Order) => {
    if (actionBusy.current) return;
    const key = `${action}-${order.id}-${order.trade_no}`;
    const now = performance.now();
    if (action !== 'update' && (armedAction?.key !== key || now >= armedAction.until)) {
      setArmedAction({ key, until: now + 5000 });
      return;
    }
    actionBusy.current = true;
    setArmedAction(null);
    actionMutation.mutate({ action, tradeNo: order.trade_no });
  };

  const assignMutation = useMutation({
    mutationFn: (_session: number) =>
      assignOrder(assignEmail, assignPlanId, assignPeriod, assignTotalYuan, t('orders.k014')),
    onSettled: () => finishAction(assignBusy),
    onSuccess: (tradeNo, session) => {
      if (assignSessionRef.current === session) setAssignOpen(false);
      toast.success(t('orders.k044', { v0: tradeNo }));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('orders.k014')),
  });

  const handleAssignSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (assignBusy.current || !assignEmail.trim() || !assignPlanId || plansQuery.isError) return;
    assignBusy.current = true;
    assignMutation.mutate(assignSessionRef.current);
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
          <span className="font-semibold text-foreground tabular-nums">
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
                  disabled={actionMutation.isPending}
                  onClick={() => act('update', row.original)}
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
          <span className="text-xs text-secondary tabular-nums">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <div className="inline-flex items-center gap-1">
            <Button
              id={`${detailIdPrefix}-${row.original.id}`}
              type="button"
              variant="ghost"
              size="icon"
              onClick={(event) => {
                detailTriggerId.current = event.currentTarget.id;
                setArmedAction(null);
                setSelected(row.original);
              }}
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
                      disabled={actionMutation.isPending}
                  onClick={() => act('paid', row.original)}
                  title={t('orders.k022')}
                >
                  <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                      disabled={actionMutation.isPending}
                  onClick={() => act('cancel', row.original)}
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
    [armedAction, actionMutation, detailIdPrefix, t],
  );

  const orders = ordersQuery.isError ? undefined : ordersQuery.data;
  const pageOrders = orders?.data ?? [];
  const pageLedger = [
    { label: t('orders.k024'), value: String(orders?.total ?? '—') },
    { label: `${t('orders.k001')} (${t('operator.thisPage')})`, value: String(pageOrders.filter((o) => o.status === 0).length) },
    { label: `${t('orders.k004')} (${t('operator.thisPage')})`, value: String(pageOrders.filter((o) => o.status === 3).length) },
    {
      label: t('operator.completedAmount'),
      value: formatCents(pageOrders.filter((o) => o.status === 3).reduce((sum, o) => sum + o.total_amount, 0)),
    },
  ];
  const pageCount = Math.max(1, Math.ceil((orders?.total ?? 0) / ORDER_PAGE_SIZE));
  useEffect(() => {
    if (!ordersQuery.isSuccess || ordersQuery.isFetching || page <= pageCount) return;
    setPage((current) => current === page ? pageCount : current);
  }, [ordersQuery.isSuccess, ordersQuery.isFetching, page, pageCount]);

  return (
    <div className="space-y-5">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('orders.k024')}</h1>
          <p className="text-xs text-secondary">
            {t('orders.k046')}
          </p>
        </div>

        <Button
          type="button"
          aria-disabled={assignMutation.isPending}
          className="aria-disabled:cursor-not-allowed aria-disabled:opacity-50"
          onClick={(event) => {
            if (assignBusy.current || assignMutation.isPending) return;
            assignTrigger.current = event.currentTarget;
            setArmedAction(null);
            assignSessionRef.current += 1;
            setAssignOpen(true);
          }}
        >
          <Plus className="h-4 w-4" />
          <span>{t('orders.k025')}</span>
        </Button>
      </div>

      <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
        {pageLedger.map((cell) => (
          <div key={cell.label} className="rounded-xl border border-border bg-surface p-4">
            <span className="text-xs text-secondary">{cell.label}</span>
            <p className="mt-1 text-xl font-semibold tabular-nums">{orders ? cell.value : '—'}</p>
          </div>
        ))}
      </div>

      {/* Filters */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2">
          <div className="relative w-64">
            <Search aria-hidden="true" className="pointer-events-none absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2 text-muted" />
            <Input
              ref={filterInput}
              type="search"
              aria-label={t('orders.k026')}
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
            aria-label={t('orders.k027')}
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
            <option value="4">{t('orders.k005')}</option>
            <option value="5">{t('orders.k051')}</option>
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

      {armedAction && <p role="alert" className="text-xs font-medium text-warning">{t('operator.confirmAgain')}</p>}
      {ordersQuery.isError ? <LoadError query={ordersQuery} /> : (
        <DataTable
          columns={columns}
          data={pageOrders}
          isLoading={ordersQuery.isLoading}
          pagination={{ page, pageSize: ORDER_PAGE_SIZE, total: orders?.total ?? 0, onPageChange: setPage }}
        />
      )}

      {/* Order Detail Drawer */}
      <Dialog
        open={selected !== null}
        onOpenChange={(open) => {
          if (!open) setSelected(null);
        }}
      >
        <DrawerContent className="max-w-lg" onCloseAutoFocus={(event) => {
          const trigger = detailTriggerId.current && document.getElementById(detailTriggerId.current);
          const target = trigger || filterInput.current;
          if (target) { event.preventDefault(); target.focus(); }
        }}>
          <DialogHeader>
            <DialogTitle>{t('orders.k029')}</DialogTitle>
            <DialogDescription className="font-mono">
              {selected?.trade_no ?? ''}
            </DialogDescription>
          </DialogHeader>

          {detailQuery.isError ? <LoadError query={detailQuery} /> : !detailQuery.data ? (
            <p className="py-6 text-sm text-secondary">{t('orders.k030')}</p>
          ) : (
            <div className="mt-5 space-y-4 text-sm tabular-nums">
              <div className="grid grid-cols-2 gap-3 rounded-xl border border-border bg-subtle/30 p-4">
                <div>
                  <span className="text-xs text-secondary">{t('orders.k031')}</span>
                  <p className="mt-0.5 text-lg font-semibold text-foreground">
                    {formatCents(detailQuery.data.total_amount + (detailQuery.data.handling_amount ?? 0))}
                  </p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.k018')}</span>
                  <p className="mt-0.5 text-foreground">{formatCents(detailQuery.data.total_amount)}</p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.fee')}</span>
                  <p className="mt-0.5 text-foreground">{formatCents(detailQuery.data.handling_amount)}</p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('orders.k032')}</span>
                  <p className="mt-0.5 font-medium text-foreground">
                    {ORDER_STATUS_LABELS[detailQuery.data.status]
                      ? t(ORDER_STATUS_LABELS[detailQuery.data.status])
                      : detailQuery.data.status}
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
                  <p className="mt-0.5 font-mono text-xs break-all text-foreground">
                    {detailQuery.data.callback_no ?? '—'}
                  </p>
                </div>
              </div>
            </div>
          )}
        </DrawerContent>
      </Dialog>

      {/* Manual Assign Order Modal */}
      <Dialog open={assignOpen} onOpenChange={(o) => { if (!o && assignBusy.current) return; if (!o) assignSessionRef.current += 1; setAssignOpen(o); }}>
        <DialogContent className="max-w-md" disableOverlayDismiss onCloseAutoFocus={(event) => {
          if (assignTrigger.current?.isConnected) { event.preventDefault(); assignTrigger.current.focus(); }
        }}>
          <DialogHeader>
            <DialogTitle>{t('orders.k037')}</DialogTitle>
            <DialogDescription>{t('orders.k038')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleAssignSubmit} className="space-y-4">
            {/* C16-P2-3 (`round16_dialog_input_disable`) */}
            <fieldset disabled={assignMutation.isPending} className="space-y-4 min-w-0">
            <div className="space-y-1.5">
              <Label htmlFor={`${assignFieldId}-email`}>{t('orders.k039')}</Label>
              <Input
                id={`${assignFieldId}-email`}
                type="email"
                required
                placeholder="user@example.com"
                value={assignEmail}
                onChange={(e) => setAssignEmail(e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={`${assignFieldId}-plan`}>{t('orders.k040')}</Label>
              {plansQuery.isError && <LoadError query={plansQuery} />}
              <Select
                id={`${assignFieldId}-plan`}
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
                <Label htmlFor={`${assignFieldId}-period`}>{t('orders.k042')}</Label>
                <Select id={`${assignFieldId}-period`} value={assignPeriod} onChange={(e) => setAssignPeriod(e.target.value)}>
                  {PLAN_PERIOD_KEYS.map((k) => (
                    <option key={k} value={k}>
                      {planPeriodLabel(k)}
                    </option>
                  ))}
                </Select>
              </div>

              <div className="space-y-1.5">
                <Label htmlFor={`${assignFieldId}-amount`}>{t('orders.k043')}</Label>
                <Input
                  id={`${assignFieldId}-amount`}
                  inputMode="decimal"
                  value={assignTotalYuan}
                  onChange={(e) => setAssignTotalYuan(e.target.value)}
                />
              </div>
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" disabled={assignMutation.isPending} onClick={() => { if (!assignBusy.current) { assignSessionRef.current += 1; setAssignOpen(false); } }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={assignMutation.isPending || plansQuery.isError}>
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
