import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import {
  ArrowLeft,
  CheckCircle2,
  CreditCard,
  ExternalLink,
  Loader2,
  XCircle,
} from 'lucide-react';
import { SafeQrCode } from '@/components/SafeQrCode';
import { useEffect, useMemo, useRef, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope, unwrapRaw } from '@/api/client';
import { isSafeHttpsUrl, isSafeImageUrl } from '@/lib/safeUrl';
import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { formatCents, formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { QueryError } from '@/components/ui/query-state';
import { pollingInterval } from '@/lib/polling';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

// "Completed" is toasted at most once per tradeNo per SPA session: a
// remount can observe an already-completed order (stale cached order
// status + fresh poll returning 3) — that is not a new completion.
const toastedCompletedTradeNos = new Set<string>();

export function OrderDetailPage({ tradeNo }: { tradeNo: string }) {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [selectedMethodId, setSelectedMethodId] = useState<number | null>(null);
  const [qrPayload, setQrPayload] = useState<string | null>(null);
  const [redirectPayUrl, setRedirectPayUrl] = useState<string | null>(null);
  // C7-P1-1: payable frozen at checkout initiation.
  const [snapshotPayableCents, setSnapshotPayableCents] = useState<number | null>(null);

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });

  const orderQuery = useQuery({
    queryKey: ['user', 'order', tradeNo],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v1/user/order/detail', {
          params: { query: { trade_no: tradeNo } },
        }),
      ),
  });

  const order = orderQuery.data;

  const methodsQuery = useQuery({
    queryKey: ['user', 'payment-methods'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/order/getPaymentMethod')),
    enabled: order?.status === 0,
  });

  const paymentMethods = methodsQuery.data ?? [];

  useEffect(() => {
    if (
      selectedMethodId !== null &&
      paymentMethods.length > 0 &&
      !paymentMethods.some((m) => m.id === selectedMethodId)
    ) {
      setSelectedMethodId(paymentMethods[0]?.id ?? null);
      setQrPayload(null);
      setRedirectPayUrl(null);
      return;
    }
    if (selectedMethodId !== null) return;
    if (order?.payment_id) {
      setSelectedMethodId(order.payment_id);
    } else if (paymentMethods[0]) {
      setSelectedMethodId(paymentMethods[0].id);
    }
  }, [order?.payment_id, paymentMethods, selectedMethodId]);

  // Automatic 3-second order status polling while pending (0) or activating (1)
  const shouldPoll = order?.status === 0 || order?.status === 1;
  const checkQuery = useQuery({
    queryKey: ['user', 'order-check', tradeNo],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v1/user/order/check', {
          params: { query: { trade_no: tradeNo } },
        }),
      ),
    enabled: shouldPoll,
    refetchInterval: shouldPoll ? pollingInterval(3000) : false,
  });

  useEffect(() => {
    const latestStatus = checkQuery.data;
    if (latestStatus === undefined || !order || latestStatus === order.status) {
      return;
    }
    void queryClient.invalidateQueries({ queryKey: ['user', 'order', tradeNo] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'subscribe'] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
    if (latestStatus !== 0) {
      setQrPayload(null);
      setRedirectPayUrl(null);
    }
    if (latestStatus === 3) {
      if (!toastedCompletedTradeNos.has(tradeNo)) {
        toastedCompletedTradeNos.add(tradeNo);
        toast.success(
          t(order?.type === 5 ? 'order.completedTopupHint' : 'order.completedHint'),
        );
      }
    }
  }, [checkQuery.data, order, queryClient, t, toast, tradeNo]);

  // M05: one idempotency key per checkout intent (order + method).
  // Double-clicks and retries reuse the key so the backend returns
  // the same gateway session instead of creating a second one;
  // switching method starts a new intent.
  const checkoutKeyRef = useRef<{ method: number | null; key: string } | null>(null);
  const checkoutIdempotencyKey = () => {
    if (checkoutKeyRef.current?.method !== selectedMethodId) {
      checkoutKeyRef.current = {
        method: selectedMethodId,
        key:
          typeof crypto !== 'undefined' && 'randomUUID' in crypto
            ? crypto.randomUUID()
            : `${tradeNo}-${Date.now()}-${Math.random().toString(36).slice(2)}`,
      };
    }
    return checkoutKeyRef.current.key;
  };

  const checkoutMutation = useMutation({
    mutationFn: async (vars: { method: number | null; payable: number }) =>
      unwrapRaw(
        await apiClient.POST('/api/v1/user/order/checkout', {
          body: {
            trade_no: tradeNo,
            method: vars.method,
            idempotency_key: checkoutIdempotencyKey(),
          },
        }),
      ),
    onSuccess: (res, vars) => {
      // C7-P1-1: discard a result whose initiating method is no
      // longer selected (QR/amount must match the shown method).
      if (vars.method !== selectedMethodId) return;
      setSnapshotPayableCents(vars.payable);
      if (res.type === -1) {
        // Mark toasted so the status poll below does not toast a second time.
        toastedCompletedTradeNos.add(tradeNo);
        void queryClient.invalidateQueries({ queryKey: ['user', 'order', tradeNo] });
        void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
        void queryClient.invalidateQueries({ queryKey: ['user', 'subscribe'] });
        void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
        toast.success(
          t(order?.type === 5 ? 'order.completedTopupHint' : 'order.completedHint'),
        );
        return;
      }
      if (res.type === 0 && typeof res.data === 'string' && res.data.length <= 8192) {
        setRedirectPayUrl(null);
        setQrPayload(res.data);
        return;
      }
      if (res.type === 1 && typeof res.data === 'string') {
        if (!isSafeHttpsUrl(res.data)) {
          toast.error(t('Request failed, please try again later'));
          return;
        }
        setQrPayload(null);
        setRedirectPayUrl(res.data);
        window.open(res.data, '_blank', 'noopener,noreferrer');
        return;
      }
      toast.error(t('Request failed, please try again later'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const cancelMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/order/cancel', {
          body: { trade_no: tradeNo },
        }),
      ),
    onSuccess: () => {
      setQrPayload(null);
      setRedirectPayUrl(null);
      void queryClient.invalidateQueries({ queryKey: ['user', 'order', tradeNo] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const activeMethod = useMemo(
    () => paymentMethods.find((m) => m.id === selectedMethodId) ?? null,
    [paymentMethods, selectedMethodId],
  );

  const handlingFeeCents = useMemo(() => {
    if (!order) return 0;
    if (order.status !== 0) return order.handling_amount ?? 0;
    if (order.total_amount <= 0 || !activeMethod) return 0;
    const fixed = Math.max(0, activeMethod.handling_fee_fixed ?? 0);
    const pct = Number(activeMethod.handling_fee_percent ?? 0);
    const pctFee =
      Number.isFinite(pct) && pct > 0 ? Math.round((order.total_amount * pct) / 100) : 0;
    return fixed + pctFee;
  }, [activeMethod, order]);

  const payableCents = (order?.total_amount ?? 0) + handlingFeeCents;

  return (
    <div className="space-y-6">
      <div className="flex items-center justify-between gap-4">
        <div className="flex items-center gap-3">
          <Button asChild variant="outline" size="sm">
            <Link to="/orders">
              <ArrowLeft className="h-4 w-4 rtl:rotate-180" />
              <span>{t('common.back')}</span>
            </Link>
          </Button>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">
            {t('order.detailTitle')}
          </h1>
        </div>
      </div>

      {orderQuery.isError && !order ? (
        <QueryError onRetry={() => void orderQuery.refetch()} />
      ) : orderQuery.isLoading || !order ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
          {/* Left: Order Breakdown */}
          <section className="xb-surface rounded-2xl p-6 sm:p-7 lg:col-span-7 space-y-5">
            <div className="flex flex-wrap items-start justify-between gap-3 border-b border-border/80 pb-4">
              <div>
                <p className="text-xs text-secondary">{t('order.tradeNo')}</p>
                <p className="mt-1 font-mono text-sm font-semibold text-foreground">
                  {order.trade_no}
                </p>
              </div>
              <span className="rounded-lg bg-brand-soft px-2.5 py-1 text-xs font-semibold text-brand">
                {t(`order.status.${order.status}`)}
              </span>
            </div>

            <div className="grid grid-cols-2 gap-4 text-sm">
              <div>
                <span className="text-xs text-secondary">{t('dash.currentPlan')}</span>
                <p className="mt-0.5 font-medium text-foreground">
                  {order.type === 5
                    ? t('order.type.5')
                    : (order.plan?.name ?? `#${order.plan_id}`)}
                </p>
              </div>
              <div>
                <span className="text-xs text-secondary">{t('order.period')}</span>
                <p className="mt-0.5 font-medium text-foreground">
                  {order.type === 5
                    ? '—'
                    : `${t(`plan.period.${order.period}`)} (${t(`order.type.${order.type}`)})`}
                </p>
              </div>
              <div>
                <span className="text-xs text-secondary">{t('order.createdAt')}</span>
                <p className="mt-0.5 text-foreground tabular-nums">
                  {formatDateTime(order.created_at)}
                </p>
              </div>
              {order.paid_at && (
                <div>
                  <span className="text-xs text-secondary">{t('order.paidAt')}</span>
                  <p className="mt-0.5 text-foreground tabular-nums">
                    {formatDateTime(order.paid_at)}
                  </p>
                </div>
              )}
              {order.callback_no && (
                <div className="col-span-2">
                  <span className="text-xs text-secondary">{t('order.callbackNo')}</span>
                  <p className="mt-0.5 font-mono text-xs text-foreground">{order.callback_no}</p>
                </div>
              )}
            </div>

            <div className="space-y-2 border-t border-border pt-4 text-sm tabular-nums">
              {order.discount_amount !== null &&
                order.discount_amount !== undefined &&
                order.discount_amount > 0 && (
                  <div className="flex items-center justify-between text-success">
                    <span>{t('plan.discount')}</span>
                    <span>-{formatCents(order.discount_amount, currencySymbol)}</span>
                  </div>
                )}
              {order.surplus_amount !== null &&
                order.surplus_amount !== undefined &&
                order.surplus_amount > 0 && (
                  <div className="flex items-center justify-between text-secondary">
                    <span>{t('order.surplusDeducted')}</span>
                    <span>-{formatCents(order.surplus_amount, currencySymbol)}</span>
                  </div>
                )}
              {order.balance_amount !== null &&
                order.balance_amount !== undefined &&
                order.balance_amount > 0 && (
                  <div className="flex items-center justify-between text-secondary">
                    <span>{t('order.balanceDeducted')}</span>
                    <span>-{formatCents(order.balance_amount, currencySymbol)}</span>
                  </div>
                )}
              {handlingFeeCents > 0 && (
                <div className="flex items-center justify-between text-secondary">
                  <span>{t('order.handlingFee')}</span>
                  <span>+{formatCents(handlingFeeCents, currencySymbol)}</span>
                </div>
              )}
              <div className="flex items-center justify-between pt-2 text-lg font-semibold text-foreground">
                <span>{t('order.amount')}</span>
                <span>{formatCents(payableCents, currencySymbol)}</span>
              </div>
            </div>
          </section>

          {/* Right: Payment Gateway Selection & Polling */}
          <section className="xb-surface rounded-2xl p-6 sm:p-7 lg:col-span-5 flex flex-col justify-between gap-5">
            {order.status === 0 ? (
              <>
                <div className="space-y-4">
                  <h2 className="text-base font-bold text-foreground">
                    {t('order.paymentMethod')}
                  </h2>

                  {order.total_amount > 0 && methodsQuery.isError ? (
                    <QueryError onRetry={() => void methodsQuery.refetch()} />
                  ) : order.total_amount > 0 && !methodsQuery.isLoading && paymentMethods.length === 0 ? (
                    <p className="text-sm text-danger">{t('topup.noMethod')}</p>
                  ) : order.total_amount > 0 && (
                    <div className="space-y-2.5">
                      {paymentMethods.map((method) => {
                        const selected = method.id === selectedMethodId;
                        return (
                          <button
                            key={method.id}
                            type="button"
                            disabled={checkoutMutation.isPending}
                            onClick={() => { setSelectedMethodId(method.id); setQrPayload(null); setRedirectPayUrl(null); setSnapshotPayableCents(null); }}
                            className={cn(
                              'flex w-full items-center justify-between rounded-xl border px-4 py-3 text-start text-sm transition-[border-color,background-color,color] duration-180 cursor-pointer',
                              selected
                                ? 'border-brand bg-brand-soft text-brand font-semibold'
                                : 'border-border bg-surface text-foreground hover:bg-subtle/60',
                            )}
                          >
                            <span className="flex items-center gap-2.5">
                              {isSafeImageUrl(method.icon) ? (
                                <img
                                  src={method.icon}
                                  alt={method.name}
                                  referrerPolicy="no-referrer"
                                  className="h-5 w-5 rounded object-contain"
                                />
                              ) : (
                                <CreditCard className="h-4 w-4 shrink-0" />
                              )}
                              <span>{method.name}</span>
                            </span>
                          </button>
                        );
                      })}
                    </div>
                  )}

                  {redirectPayUrl && (
                    <a
                      href={redirectPayUrl}
                      target="_blank"
                      rel="noreferrer"
                      className="inline-flex w-full items-center justify-center gap-2 rounded-lg border border-brand/40 bg-brand-soft px-4 py-2.5 text-xs font-medium text-brand hover:underline"
                    >
                      <span>{t('order.openPayPage')}</span>
                      <ExternalLink className="h-3.5 w-3.5" />
                    </a>
                  )}

                  <div className="flex items-center gap-2 text-xs text-secondary">
                    <Loader2 className="h-3.5 w-3.5 animate-spin text-brand shrink-0" />
                    <span>{t('order.pollingHint')}</span>
                  </div>
                </div>

                <div className="space-y-2.5">
                  <Button
                    type="button"
                    className="w-full"
                    disabled={
                      checkoutMutation.isPending ||
                      cancelMutation.isPending ||
                      (order.total_amount > 0 && !activeMethod)
                    }
                    onClick={() => checkoutMutation.mutate({ method: selectedMethodId, payable: payableCents })}
                  >
                    {order.total_amount <= 0 ? t('order.settleFree') : t('order.payNow')}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    className="w-full"
                    disabled={cancelMutation.isPending || checkoutMutation.isPending}
                    onClick={() => cancelMutation.mutate()}
                  >
                    <XCircle className="h-4 w-4" />
                    <span>{t('order.cancelOrder')}</span>
                  </Button>
                </div>
              </>
            ) : order.status === 3 ? (
              <div className="flex flex-col items-center justify-center py-8 text-center gap-3">
                <CheckCircle2 className="h-10 w-10 text-success" />
                <p className="text-sm font-medium text-foreground">
                  {t(order.type === 5 ? 'order.completedTopupHint' : 'order.completedHint')}
                </p>
                <Button asChild variant="outline" size="sm" className="mt-2">
                  <Link to="/dashboard">{t('nav.dashboard')}</Link>
                </Button>
              </div>
            ) : (
              <div className="flex flex-col items-center justify-center py-8 text-center gap-3">
                <p className="text-sm text-secondary">
                  {order.status === 2
                    ? t(
                        order.type === 5
                          ? 'order.cancelledTopupHint'
                          : 'order.cancelledHint',
                      )
                    : order.status === 1
                      ? t('order.processingHint')
                      : order.status === 4 || order.status === 5
                        ? t(`order.status.${order.status}`)
                        : t('order.pollingHint')}
                </p>
                <Button asChild variant="outline" size="sm">
                  <Link to={order.type === 5 ? '/topup' : '/plans'}>
                    {order.type === 5 ? t('topup.title') : t('nav.plans')}
                  </Link>
                </Button>
              </div>
            )}
          </section>
        </div>
      )}

      {/* QR Code Payment Dialog */}
      <Dialog
        open={qrPayload !== null}
        onOpenChange={(open) => {
          if (!open) setQrPayload(null);
        }}
      >
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>{t('order.payNow')}</DialogTitle>
            <DialogDescription>{t('order.scanQrToPay')}</DialogDescription>
          </DialogHeader>
          {qrPayload && (
            <div className="flex flex-col items-center gap-4 py-2">
              <div className="rounded-xl border border-border bg-white p-3">
                <SafeQrCode value={qrPayload} size={216} level="M" />
              </div>
              <p className="text-sm font-semibold text-foreground tabular-nums">
                {t('order.amount')}: {formatCents(snapshotPayableCents ?? payableCents, currencySymbol)}
              </p>
              <div className="flex items-center gap-2 text-xs text-secondary">
                <Loader2 className="h-3.5 w-3.5 animate-spin text-brand" />
                <span>{t('order.pollingHint')}</span>
              </div>
            </div>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
