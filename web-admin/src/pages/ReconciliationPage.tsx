import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Scale } from 'lucide-react';
import { useEffect, useId, useMemo, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { Input, Select } from '@/components/ui/input';
import { formatCents, formatDateTime, parseStrictNonNegativeInt } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { useT } from '@/i18n';

type PaymentRow = Schemas['PaymentReconciliationDto'];

// Only this reason uses zero to stand for an unknown fiat amount.
function fiatPending(row: PaymentRow) {
  return row.reason === 'coin_amount_mismatch' && row.paid_amount === 0;
}

// Stripe's stored callback keys identify a cumulative intent total or an individual refund.
const STRIPE_REFUND_KEY = /^(pi_[^:]+)(?::refund:(re_[^:]+))?:gateway_refund(?::more\d+)?$/;

const STATUS_LABELS: Record<string, string> = {
  pending_refund: 'reconciliation.k004',
  refunded: 'reconciliation.k005',
  confirmed: 'reconciliation.k006',
  superseded: 'reconciliation.k040',
};

export function ReconciliationPage() {
  const t = useT();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [page, setPage] = useState(1);
  const [statusFilter, setStatusFilter] = useState<string>('pending_refund');
  const statusSelect = useRef<HTMLSelectElement>(null);
  const actionId = useId();
  const panelTriggerId = useRef<string | null>(null);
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
    row: PaymentRow;
    mode: 'refunded' | 'clawback';
    session: number;
  } | null>(null);
  const panelSessionRef = useRef(0);
  const panelForm = useRef<HTMLFormElement>(null);
  // Block a second click even before React renders the pending state.
  const submitting = useRef(false);
  const finishSubmission = () => { submitting.current = false; };
  const [gatewayRefundNo, setGatewayRefundNo] = useState('');
  const [refundAmount, setRefundAmount] = useState('');
  const [confirmReturned, setConfirmReturned] = useState(false);
  const [clawbackResult, setClawbackResult] =
    useState<Schemas['OrderClawbackResultDto'] | null>(null);

  const openPanel = (row: PaymentRow, mode: 'refunded' | 'clawback', triggerId: string) => {
    if (submitting.current) return;
    setArmed(null);
    panelTriggerId.current = triggerId;
    panelSessionRef.current += 1;
    setPanel({ row, mode, session: panelSessionRef.current });
    setGatewayRefundNo('');
    setRefundAmount(row.paid_amount > 0 && Number.isSafeInteger(row.paid_amount) ? String(row.paid_amount) : '');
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
    }) => {
      const updated = unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/reconciliation/update', {
          params: { path: adminPathParams() },
          body,
        }),
      );
      if (updated !== true) throw new Error('Reconciliation update was not confirmed');
    },
    onSuccess: (_data, vars) => {
      toast.success(t('reconciliation.k016'));
      setPanel((cur) =>
        cur && vars.session !== undefined && cur.row.id === vars.body.id && cur.session === vars.session
          ? null
          : cur,
      );
      return queryClient.invalidateQueries({ queryKey: ['admin', 'reconciliation'] });
    },
    onSettled: finishSubmission,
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
      if (vars.session === panelSessionRef.current) setClawbackResult(res);
      toast.success(t('reconciliation.k027'));
      return queryClient.invalidateQueries({ queryKey: ['admin', 'reconciliation'] });
    },
    onSettled: finishSubmission,
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('reconciliation.k017')),
  });

  const saving = updateMutation.isPending || clawbackMutation.isPending;
  useEffect(() => {
    if (panel) {
      const form = panelForm.current;
      form?.querySelector('input')?.focus({ preventScroll: true });
      form?.scrollIntoView({ block: 'center' });
      const onKey = (event: KeyboardEvent) => {
        if (event.key === 'Escape' && !event.defaultPrevented && !submitting.current) {
          event.preventDefault();
          setPanel(null);
        }
      };
      document.addEventListener('keydown', onKey);
      return () => document.removeEventListener('keydown', onKey);
    }
    if (saving || !panelTriggerId.current) return;
    const trigger = document.getElementById(panelTriggerId.current);
    if (trigger instanceof HTMLButtonElement && !trigger.disabled) trigger.focus();
    else statusSelect.current?.focus();
    panelTriggerId.current = null;
  }, [panel, saving]);

  const submitPanel = () => {
    if (!panel || submitting.current || clawbackResult) return;
    if (!gatewayRefundNo.trim()) {
      toast.error(t('reconciliation.k038'));
      return;
    }
    const cents = parseStrictNonNegativeInt(refundAmount);
    if (cents === null || cents === 0 ||
        (cents !== undefined && panel.row.paid_amount > 0 && cents > panel.row.paid_amount)) {
      toast.error(t('reconciliation.invalidRefund'));
      return;
    }
    const amount = cents ?? null;
    if (panel.mode === 'refunded') {
      submitting.current = true;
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
      submitting.current = true;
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

  const columns = useMemo<ColumnDef<PaymentRow>[]>(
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
          <span className="font-semibold text-foreground tabular-nums">
            {fiatPending(row.original) ? t('reconciliation.fiatPending') : formatCents(row.original.paid_amount)}
          </span>
        ),
      },
      {
        accessorKey: 'status',
        header: t('reconciliation.k011'),
        cell: ({ row }) => (
          <div className="text-xs">
            <span className="rounded-full bg-subtle px-2 py-0.5 text-[11px] text-muted">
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
          <span className="whitespace-nowrap text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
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
                disabled={saving || panel !== null}
                id={`${actionId}-refund-${row.original.id}`}
                onClick={(event) => openPanel(row.original, 'refunded', event.currentTarget.id)}
              >
                <CheckCircle2 className="h-3.5 w-3.5" />
                <span>{t('reconciliation.k014')}</span>
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={saving || panel !== null}
                id={`${actionId}-clawback-${row.original.id}`}
                onClick={(event) => openPanel(row.original, 'clawback', event.currentTarget.id)}
              >
                <span>{t('reconciliation.k020')}</span>
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={saving || panel !== null}
                onClick={() => {
                  if (submitting.current) return;
                  const key = `${row.original.id}-confirmed`;
                  if (armed !== key) return setArmed(key);
                  setArmed(null);
                  submitting.current = true;
                  updateMutation.mutate({ body: { id: row.original.id, status: 'confirmed' } });
                }}
              >
                <Scale className="h-3.5 w-3.5" />
                <span>{armed === `${row.original.id}-confirmed` ? t('operator.confirmAgain') : t('reconciliation.k015')}</span>
              </Button>
            </div>
          ) : (
            <span className="text-xs text-secondary">—</span>
          ),
      },
    ],
    [actionId, armed, panel, saving, updateMutation, t],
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
    const gatewayMaxByOrder = new Map<string, number>();
    const stripeByIntent = new Map<string, { cumulative: number; parts: Map<string, number> }>();
    let sum = 0;
    let pending = 0;
    for (const r of inStatus) {
      const stripe = r.reason === 'gateway_refund' && STRIPE_REFUND_KEY.exec(r.callback_no);
      if (fiatPending(r)) {
        pending++;
      } else if (stripe) {
        const [, intent, refund] = stripe;
        const key = `${r.order_id}|${r.payment_id ?? ''}|${intent}`;
        const amounts = stripeByIntent.get(key) ?? { cumulative: 0, parts: new Map<string, number>() };
        if (refund) amounts.parts.set(refund, Math.max(amounts.parts.get(refund) ?? 0, r.paid_amount));
        else amounts.cumulative = Math.max(amounts.cumulative, r.paid_amount);
        stripeByIntent.set(key, amounts);
      } else if (r.reason.startsWith('gateway_')) {
        // Keep the existing maximum for other gateway rows, separately by payment and reason.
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
    for (const { cumulative, parts } of stripeByIntent.values()) {
      let partTotal = 0;
      for (const amount of parts.values()) partTotal += amount;
      // Cumulative and individual receipts cover the same money.
      sum += Math.max(cumulative, partTotal);
    }
    return { status, count: inStatus.length, sum, pending };
  });

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('reconciliation.k001')}</h1>
        <p className="text-xs text-secondary">{t('reconciliation.k002')}</p>
      </div>

      <div className="grid grid-cols-2 gap-3 sm:grid-cols-3">
        {ledger.map((cell) => (
          <div key={cell.status} className="rounded-xl border border-border bg-surface p-4">
            <span className="text-xs text-secondary">
              {t(STATUS_LABELS[cell.status])}
              <span className="ml-2">({t('operator.thisPage')})</span>
              {listQuery.data && <span className="ml-2 tabular-nums">×{cell.count}</span>}
            </span>
            <p className="mt-1 text-xl font-semibold tabular-nums">
              {!listQuery.data || (cell.pending > 0 && cell.pending === cell.count) ? '—' : formatCents(cell.sum)}
            </p>
            {cell.pending > 0 && (
              <p className="mt-1 text-xs text-secondary">{t('reconciliation.pendingCount', { count: cell.pending })}</p>
            )}
          </div>
        ))}
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <Select
          ref={statusSelect}
          aria-label={t('reconciliation.k011')}
          className="w-36"
          value={statusFilter}
          onChange={(e) => {
            setArmed(null);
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

      <section className="rounded-xl border border-destructive/40 bg-destructive/5 p-4 text-xs font-medium text-foreground">
        {t('reconciliation.k019')}
      </section>

      {panel && (
        <form
          ref={panelForm}
          aria-labelledby={actionId}
          aria-busy={saving}
          className="space-y-4 rounded-xl border border-border bg-surface p-5"
          onSubmit={(event) => {
            event.preventDefault();
            submitPanel();
          }}
        >
          <h3 id={actionId} className="scroll-mt-20 text-sm font-semibold text-foreground">
            {t(panel.mode === 'clawback' ? 'reconciliation.k020' : 'reconciliation.k014')}
            <span className="ml-2 break-all font-mono text-sm font-medium text-secondary">
              {panel.row.trade_no}
            </span>
          </h3>
          <fieldset disabled={saving} className="min-w-0 space-y-4">
            <p className="text-sm text-secondary">
              {t('reconciliation.k010')}{' '}
              {fiatPending(panel.row) ? t('reconciliation.fiatPending') : formatCents(panel.row.paid_amount)}
            </p>
            {panel.row.notes && <p className="whitespace-pre-wrap break-all text-sm text-secondary">{panel.row.notes}</p>}
            {fiatPending(panel.row) && (
              <p className="text-sm font-medium">{t('reconciliation.verifyRefund')}</p>
            )}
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
                  onChange={(e) => setRefundAmount(e.target.value)}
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
                type="submit"
                disabled={saving || !!clawbackResult}
              >
                {panel.mode === 'clawback'
                  ? t('reconciliation.k025')
                  : t('reconciliation.k024')}
              </Button>
              <Button type="button" variant="outline" disabled={saving} onClick={() => setPanel(null)}>
                {t('reconciliation.k026')}
              </Button>
            </div>
          </fieldset>
        </form>
      )}

      {listQuery.isError && (
        <div role="alert" className="flex items-center justify-between gap-3 text-danger">
          {t('common.loadFailed')}
          <Button variant="outline" disabled={listQuery.isFetching} onClick={() => void listQuery.refetch()}>
            {t('login.k027')}
          </Button>
        </div>
      )}
      {(!listQuery.isError || listQuery.data) && <DataTable
        getRowId={(row) => String(row.id)}
        columns={columns}
        data={listQuery.data?.data ?? []}
        isLoading={listQuery.isLoading}
        pagination={{
          page,
          pageSize: 15,
          total: listQuery.data?.total ?? 0,
          onPageChange: next => { setArmed(null); setPage(next); },
        }}
      />}
    </div>
  );
}
