import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Scale } from 'lucide-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { Input, Select } from '@/components/ui/input';
import { formatCents, formatDateTime } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

const STATUS_LABELS: Record<string, string> = {
  pending_refund: 'reconciliation.k004',
  refunded: 'reconciliation.k005',
  confirmed: 'reconciliation.k006',
  superseded: 'reconciliation.k040',
};

/** Minimal reconciliation list + handling (audit #13): rows written by the
 *  amount-mismatch and dead-lettered-PROCESSING paths finally have a place
 *  to be reviewed and closed (refunded = money returned, confirmed =
 *  verified legitimate payment to keep). */
export function ReconciliationPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [page, setPage] = useState(1);
  const [statusFilter, setStatusFilter] = useState<string>('pending_refund');
  const [armed, setArmed] = useState<string | null>(null);
  useEffect(() => {
    if (!armed) return;
    const timer = setTimeout(() => setArmed(null), 5000);
    return () => clearTimeout(timer);
  }, [armed]);
  // M03: refund-record / clawback panel state. Both actions require
  // the gateway refund number; clawback additionally requires the
  // explicit platform-refund confirmation checkbox.
  const [panel, setPanel] = useState<{
    row: Schemas['PaymentReconciliationDto'];
    mode: 'refunded' | 'clawback';
    session: number;
  } | null>(null);
  const panelSessionRef = useRef(0);
  const [gatewayRefundNo, setGatewayRefundNo] = useState('');
  const [refundAmount, setRefundAmount] = useState('');
  const [confirmReturned, setConfirmReturned] = useState(false);
  const [clawbackResult, setClawbackResult] =
    useState<Schemas['OrderClawbackResultDto'] | null>(null);

  const openPanel = (row: Schemas['PaymentReconciliationDto'], mode: 'refunded' | 'clawback') => {
    panelSessionRef.current += 1;
    setPanel({ row, mode, session: panelSessionRef.current });
    setGatewayRefundNo('');
    setRefundAmount(String(row.paid_amount));
    setConfirmReturned(false);
    setClawbackResult(null);
  };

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
    // Round-10 C10-P1-1: session travels with vars; comparing the
    // panel's session to the ref was a tautology.
    mutationFn: async ({
      body,
    }: {
      body: Schemas['PaymentReconciliationUpdateRequest'];
      session?: number;
    }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/reconciliation/update', {
          params: { path: adminPathParams() },
          body,
        }),
      ),
    onSuccess: (_data, vars) => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'reconciliation'] });
      toast.success(t('reconciliation.k016'));
      setPanel((cur) =>
        cur && vars.session !== undefined && cur.row.id === vars.body.id && cur.session === vars.session
          ? null
          : cur,
      );
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('reconciliation.k017')),
  });

  const clawbackMutation = useMutation({
    mutationFn: async ({
      body,
    }: {
      body: Schemas['OrderClawbackRequest'];
      session?: number;
    }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/reconciliation/clawback', {
          params: { path: adminPathParams() },
          body,
        }),
      ),
    onSuccess: (res, vars) => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'reconciliation'] });
      setPanel((cur) => {
        if (
          cur &&
          vars.session !== undefined &&
          cur.row.id === vars.body.reconciliation_id &&
          cur.session === vars.session
        ) {
          setClawbackResult(res ?? null);
        }
        return cur;
      });
      toast.success(t('reconciliation.k027'));
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('reconciliation.k017')),
  });

  const submitPanel = () => {
    if (!panel || updateMutation.isPending || clawbackMutation.isPending) return;
    if (!gatewayRefundNo.trim()) {
      toast.error(t('reconciliation.k038'));
      return;
    }
    const amount =
      refundAmount.trim() === ''
        ? null
        : /^\d+$/.test(refundAmount.trim())
          ? Number.parseInt(refundAmount.trim(), 10)
          : Number.NaN;
    if (amount !== null && !Number.isSafeInteger(amount)) {
      toast.error(t('reconciliation.k017'));
      return;
    }
    if (panel.mode === 'refunded') {
      updateMutation.mutate({
        body: {
          id: panel.row.id,
          status: 'refunded',
          gateway_refund_no: gatewayRefundNo.trim(),
          refund_amount: amount,
        },
        session: panel.session,
      });
    } else {
      if (!confirmReturned) {
        toast.error(t('reconciliation.k039'));
        return;
      }
      clawbackMutation.mutate({
        body: {
          reconciliation_id: panel.row.id,
          trade_no: panel.row.trade_no,
          gateway_refund_no: gatewayRefundNo.trim(),
          refund_amount: amount,
          confirm_refund_returned: true,
        },
        session: panel.session,
      });
    }
  };

  const columns = useMemo<ColumnDef<Schemas['PaymentReconciliationDto']>[]>(
    () => [
      {
        accessorKey: 'trade_no',
        header: t('reconciliation.k007'),
        cell: ({ row }) => (
          <div className="text-sm">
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
        cell: ({ row }) => <span className="font-mono text-sm">#{row.original.user_id}</span>,
      },
      {
        accessorKey: 'reason',
        header: t('reconciliation.k009'),
        cell: ({ row }) => (
          <div className="text-sm">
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
          <span className="font-display text-lg font-[750] text-foreground tabular-nums">
            {formatCents(row.original.paid_amount)}
          </span>
        ),
      },
      {
        accessorKey: 'status',
        header: t('reconciliation.k011'),
        cell: ({ row }) => (
          <div className="text-sm">
            <span className="inline-flex min-h-8 items-center rounded-full border border-border bg-subtle px-3 py-1 text-sm font-semibold text-foreground">
              {STATUS_LABELS[row.original.status]
                ? t(STATUS_LABELS[row.original.status])
                : row.original.status}
            </span>
            {row.original.gateway_refund_no && (
              <div className="mt-1 text-secondary">
                {t('reconciliation.k037')}:{' '}
                <span className="font-mono">{row.original.gateway_refund_no}</span>
                {row.original.refund_amount != null &&
                  ` · ${formatCents(row.original.refund_amount)}`}
              </div>
            )}
            {row.original.handled_at && (
              <div className="text-secondary">
                {t('reconciliation.k035')} #{row.original.handled_by ?? '—'} ·{' '}
                {t('reconciliation.k036')} {formatDateTime(row.original.handled_at)}
              </div>
            )}
          </div>
        ),
      },
      {
        accessorKey: 'created_at',
        header: t('reconciliation.k012'),
        cell: ({ row }) => (
          <span className="text-sm text-secondary">{formatDateTime(row.original.created_at)}</span>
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
                disabled={updateMutation.isPending || clawbackMutation.isPending}
                onClick={() => openPanel(row.original, 'refunded')}
              >
                <CheckCircle2 className="h-3.5 w-3.5" />
                <span>{t('reconciliation.k014')}</span>
              </Button>
              <Button
                type="button"
                variant="outline"
                disabled={updateMutation.isPending || clawbackMutation.isPending}
                onClick={() => openPanel(row.original, 'clawback')}
              >
                <span>{t('reconciliation.k020')}</span>
              </Button>
              <Button
                type="button"
                variant="outline"
                disabled={updateMutation.isPending || clawbackMutation.isPending}
                onClick={() => { if (updateMutation.isPending || clawbackMutation.isPending) return; const k = `${row.original.id}-confirmed`; if (armed === k) { setArmed(null); updateMutation.mutate({ body: { id: row.original.id, status: 'confirmed' } }); } else setArmed(k); }}
              >
                <Scale className="h-3.5 w-3.5" />
                <span>{armed === `${row.original.id}-confirmed` ? t('operator.confirmAgain') : t('reconciliation.k015')}</span>
              </Button>
            </div>
          ) : (
            <span className="text-sm text-secondary">—</span>
          ),
      },
    ],
    [armed, updateMutation, clawbackMutation],
  );

  const rows = listQuery.data?.data ?? [];
  const ledger = (['pending_refund', 'refunded', 'confirmed'] as const).map((status) => {
    // Round-14 A14-P2-3: superseded rows (structured status, or
    // legacy confirmed open_failed rows carrying the notes
    // marker) are excluded from count AND sum alike; a pending
    // row can never be excluded by a forged marker in notes.
    const isSuperseded = (r: (typeof rows)[number]) =>
      r.status === 'superseded' ||
      (r.status === 'confirmed' &&
        r.reason === 'open_failed' &&
        (r.notes ?? '').includes('[superseded:'));
    const inStatus = rows.filter((r) => r.status === status && !isSuperseded(r));
    // Round-10 A10-P2-4: one gateway refund can leave a cumulative
    // row plus per-refund rows for the same order; summing rows
    // double-counts. Gateway rows dedupe at the max (cumulative)
    // amount; other reasons sum per row.
    // Round-11 A附带①: dedupe key is (order, payment, reason
    // class) -- a partial refund plus a later dispute remainder,
    // or two channels, are separate money and must not collapse
    // into one max.
    const gatewayMaxByOrder = new Map<string, number>();
    let sum = 0;
    for (const r of inStatus) {
      if (r.reason.startsWith('gateway_')) {
        const key = `${r.order_id}|${r.payment_id ?? ''}|${r.reason.split(':')[0]}`;
        gatewayMaxByOrder.set(
          key,
          Math.max(gatewayMaxByOrder.get(key) ?? 0, r.paid_amount),
        );
      } else {
        sum += r.paid_amount;
      }
    }
    for (const v of gatewayMaxByOrder.values()) sum += v;
    return { status, count: inStatus.length, sum };
  });

  return (
    <div className="space-y-6">
      <PageHero
        title={t('reconciliation.k001')}
        description={t('reconciliation.k002')}
        statValue={listQuery.data?.total ?? '—'}
        statLabel={t('reconciliation.k001')}
      />

      {/* Balance ledger head: loaded-page sums by disposition, ruled columns */}
      <section className="overflow-hidden rounded-[1.25rem] border border-border bg-surface">
        <div className="grid sm:grid-cols-3 sm:divide-x sm:divide-border">
          {ledger.map((cell, i) => (
            <div
              key={cell.status}
              className={
                i === 0
                  ? 'xb-hero-stat p-6 sm:p-7'
                  : 'border-t border-border p-6 sm:border-t-0 sm:p-7'
              }
            >
              <div
                className={
                  i === 0
                    ? 'xb-hero-stat-label text-sm font-semibold'
                    : 'text-sm font-semibold text-secondary'
                }
              >
                {t(STATUS_LABELS[cell.status])}
                <span className="ml-2 text-xs">({t('operator.thisPage')})</span>
                <span className="ml-2 tabular-nums">×{cell.count}</span>
              </div>
              <div className="mt-2 font-display text-[2rem] leading-none font-[750] tracking-[-0.02em] tabular-nums">
                {formatCents(cell.sum)}
              </div>
            </div>
          ))}
        </div>
        <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border px-6 py-4">
          <span className="text-sm font-semibold text-secondary">
            {t('dataTable.k003', { v0: page, v1: Math.max(1, Math.ceil((listQuery.data?.total ?? 0) / 15)) })}
          </span>
        <Select
          className="w-44"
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
          <option value="superseded">{t('reconciliation.k040')}</option>
        </Select>
        </div>
      </section>

      <div className="xb-section-rule">
        <h2>{t('reconciliation.k001')}</h2>
        <span className="text-sm font-semibold text-secondary tabular-nums">
          {listQuery.data?.total ?? 0}
        </span>
      </div>

      {/* M03 strong notice: recording only, never a gateway refund */}
      <section className="rounded-[1.25rem] border border-destructive/40 bg-destructive/5 p-5 text-sm font-semibold text-foreground">
        {t('reconciliation.k019')}
      </section>

      {panel && (
        <section className="space-y-4 rounded-[1.25rem] border border-border bg-surface p-6">
          <h3 className="text-base font-bold text-foreground">
            {panel.mode === 'clawback'
              ? t('reconciliation.k020')
              : t('reconciliation.k014')}
            <span className="ml-2 font-mono text-sm font-medium text-secondary">
              {panel.row.trade_no}
            </span>
          </h3>
          {/* Round-17 C17-P2-1: money-record fields frozen
              while the panel mutation is in flight. */}
          <fieldset
            disabled={updateMutation.isPending || clawbackMutation.isPending}
            className="min-w-0 space-y-4"
          >
          <div className="grid gap-3 sm:grid-cols-2">
            <label className="space-y-1 text-sm">
              <span className="font-semibold text-secondary">{t('reconciliation.k021')}</span>
              <Input
                value={gatewayRefundNo}
                onChange={(e) => setGatewayRefundNo(e.target.value)}
              />
            </label>
            <label className="space-y-1 text-sm">
              <span className="font-semibold text-secondary">{t('reconciliation.k022')}</span>
              <Input
                value={refundAmount}
                inputMode="numeric"
                onChange={(e) => setRefundAmount(e.target.value.replace(/[^0-9]/g, ''))}
              />
            </label>
          </div>
          {panel.mode === 'clawback' && (
            <label className="flex items-start gap-2 text-sm text-foreground">
              <input
                type="checkbox"
                className="mt-1"
                checked={confirmReturned}
                onChange={(e) => setConfirmReturned(e.target.checked)}
              />
              <span>{t('reconciliation.k023')}</span>
            </label>
          )}
          {clawbackResult && (
            <div className="space-y-1 rounded-xl border border-border bg-subtle p-4 text-sm">
              <div className="font-semibold">{t('reconciliation.k027')}</div>
              {clawbackResult.already_done && <div>{t('reconciliation.k028')}</div>}
              <div>
                {t('reconciliation.k029')}:{' '}
                <span className="font-mono">{clawbackResult.entitlement_action}</span>
              </div>
              <div>
                {t('reconciliation.k030')}: {formatCents(clawbackResult.commission_clawed)} ·{' '}
                {t('reconciliation.k031')}: {formatCents(clawbackResult.commission_debt)}
              </div>
              <div>
                {t('reconciliation.k032')}: {formatCents(clawbackResult.balance_clawed)} ·{' '}
                {t('reconciliation.k033')}: {formatCents(clawbackResult.balance_debt)} ·{' '}
                {t('reconciliation.k034')}: {formatCents(clawbackResult.balance_restored)}
              </div>
            </div>
          )}
          <div className="flex flex-wrap gap-2">
            <Button
              type="button"
              disabled={updateMutation.isPending || clawbackMutation.isPending}
              onClick={submitPanel}
            >
              {panel.mode === 'clawback'
                ? t('reconciliation.k025')
                : t('reconciliation.k024')}
            </Button>
            <Button type="button" variant="outline" disabled={updateMutation.isPending || clawbackMutation.isPending} onClick={() => setPanel(null)}>
              {t('reconciliation.k026')}
            </Button>
          </div>
          </fieldset>
        </section>
      )}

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
