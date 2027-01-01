import { useCommConfig } from '@/api/queries';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import {
  ArrowLeft,
  ArrowRight,
  Check,
  CheckCircle2,
  CreditCard,
  ExternalLink,
  Loader2,
  ReceiptText,
  XCircle,
} from 'lucide-react';
import { SafeQrCode } from '@/components/SafeQrCode';
import { useEffect, useMemo, useRef, useState } from 'react';
import { apiClient, unwrapEnvelope } from '@/api/client';
import { checkout, checkoutKey, useCancelOrder, useGateway } from '@/lib/checkout';
import { isSafeImageUrl } from '@/lib/safeUrl';
import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { estimateFee, formatCents, formatDateTime } from '@/lib/format';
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
  const { gateway, setGateway, present, onError } = useGateway();
  const { qrPayload, redirectPayUrl } = gateway ?? {};
  const cancelMutation = useCancelOrder();

  const commConfigQuery = useCommConfig();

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
      setGateway(null);
      return;
    }
    if (selectedMethodId !== null) return;
    if (order?.payment_id) {
      setSelectedMethodId(order.payment_id);
    } else if (paymentMethods[0]) {
      setSelectedMethodId(paymentMethods[0].id);
    }
  }, [order?.payment_id, paymentMethods, selectedMethodId, setGateway]);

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
    if (!shouldPoll || latestStatus === undefined || !order || latestStatus === order.status) {
      return;
    }
    void queryClient.invalidateQueries({ queryKey: ['user', 'order', tradeNo] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'subscribe'] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
    void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
    if (latestStatus !== 0) {
      setGateway(null);
    }
    if (latestStatus === 3) {
      if (!toastedCompletedTradeNos.has(tradeNo)) {
        toastedCompletedTradeNos.add(tradeNo);
        toast.success(
          t(order?.type === 5 ? 'order.completedTopupHint' : 'order.completedHint'),
        );
      }
    }
  }, [checkQuery.data, order, queryClient, shouldPoll, t, toast, tradeNo, setGateway]);

  const canPay = order?.status === 0 && (checkQuery.data ?? 0) === 0;
  const checkoutKeyRef = useRef<{ method: number | null; key: string } | null>(null);
  const checkoutMutation = useMutation({
    mutationFn: ({ method }: { method: number | null; payable: number }) => {
      if (checkoutKeyRef.current?.method !== method) {
        checkoutKeyRef.current = { method, key: checkoutKey(tradeNo) };
      }
      return checkout(tradeNo, method, checkoutKeyRef.current.key);
    },
    onSuccess: (res, vars) => {
      if (!canPay || vars.method !== selectedMethodId) return;
      if (res.type === -1) {
        toastedCompletedTradeNos.add(tradeNo);
        void queryClient.invalidateQueries({ queryKey: ['user', 'order', tradeNo] });
        for (const key of ['orders', 'subscribe', 'info', 'stat']) {
          void queryClient.invalidateQueries({ queryKey: ['user', key] });
        }
        toast.success(t(order?.type === 5 ? 'order.completedTopupHint' : 'order.completedHint'));
        return;
      }
      if (vars.method !== null && !paymentMethods.some(m => m.id === vars.method)) return;
      present(res, vars.payable);
    },
    onError,
  });

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const activeMethod = useMemo(
    () => paymentMethods.find((m) => m.id === selectedMethodId) ?? null,
    [paymentMethods, selectedMethodId],
  );

  const amount = order?.total_amount ?? 0;
  const estimate = amount + estimateFee(amount, activeMethod);
  const displayStatus = shouldPoll ? checkQuery.data ?? order?.status : order?.status;
  const payableCents = displayStatus === 0
    ? gateway?.payable ?? estimate
    : amount + (order?.handling_amount ?? 0);
  const handlingFeeCents = payableCents - amount;

  return (
    <div className="space-y-6">
      <header className="space-y-2">
          <Button asChild variant="ghost" size="sm" className="min-h-11">
            <Link to="/orders">
              <ArrowLeft className="h-4 w-4 rtl:rotate-180" />
              <span>{t('common.back')}</span>
            </Link>
          </Button>
          <h1 className="flex items-start gap-3 text-2xl font-bold tracking-tight text-foreground">
            <ReceiptText className="mt-0.5 size-6 shrink-0 text-brand" aria-hidden="true" />
            {t('order.detailTitle')}
          </h1>
      </header>

      {orderQuery.isError && !order ? (
        <QueryError onRetry={() => void orderQuery.refetch()} />
      ) : orderQuery.isLoading || !order ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : (
        <div className="xb-order-grid">
          <section aria-label={t('order.detailTitle')} className="xb-surface xb-order-summary space-y-5">
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div className="min-w-0">
                <p className="text-xs text-secondary">{t('order.tradeNo')}</p>
                <p className="mt-1 font-mono text-sm font-semibold text-foreground [overflow-wrap:anywhere]">
                  <bdi>{order.trade_no}</bdi>
                </p>
              </div>
              <span className="xb-order-status" data-state={displayStatus} role="status">
                {t(`order.status.${displayStatus}`)}
              </span>
            </div>

            <div className="xb-order-total space-y-2.5">
              <dl className="space-y-1">
                <dt className="text-sm font-semibold text-secondary">{t('order.amount')}</dt>
                <dd aria-live="polite" aria-atomic="true"><bdi className="xb-commerce-amount">{formatCents(payableCents, currencySymbol)}</bdi></dd>
              </dl>
              {handlingFeeCents > 0 && (
                <div className="xb-receipt-line border-t border-border pt-2 text-sm text-secondary">
                  <span>{t('order.handlingFee')}</span>
                  <bdi>+{formatCents(handlingFeeCents, currencySymbol)}</bdi>
                </div>
              )}
            </div>

            <div className="grid grid-cols-2 gap-4 text-sm [overflow-wrap:anywhere]">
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
                  <p className="mt-0.5 font-mono text-xs text-foreground"><bdi>{order.callback_no}</bdi></p>
                </div>
              )}
            </div>

            {((order.discount_amount ?? 0) > 0 || (order.surplus_amount ?? 0) > 0 || (order.balance_amount ?? 0) > 0) && (
            <div className="space-y-2 border-t border-border pt-4 text-sm tabular-nums">
              {order.discount_amount !== null &&
                order.discount_amount !== undefined &&
                order.discount_amount > 0 && (
                  <div className="xb-receipt-line text-success">
                    <span>{t('plan.discount')}</span>
                    <bdi>-{formatCents(order.discount_amount, currencySymbol)}</bdi>
                  </div>
                )}
              {order.surplus_amount !== null &&
                order.surplus_amount !== undefined &&
                order.surplus_amount > 0 && (
                  <div className="xb-receipt-line text-secondary">
                    <span>{t('order.surplusDeducted')}</span>
                    <bdi>-{formatCents(order.surplus_amount, currencySymbol)}</bdi>
                  </div>
                )}
              {order.balance_amount !== null &&
                order.balance_amount !== undefined &&
                order.balance_amount > 0 && (
                  <div className="xb-receipt-line text-secondary">
                    <span>{t('order.balanceDeducted')}</span>
                    <bdi>-{formatCents(order.balance_amount, currencySymbol)}</bdi>
                  </div>
                )}
            </div>
            )}
          </section>

          <section aria-labelledby={canPay ? 'payment-method-heading' : undefined} className="xb-surface xb-order-actions flex flex-col gap-5">
            {canPay ? (
              <>
                <div className="space-y-4">
                  <h2 id="payment-method-heading" className="text-lg font-bold text-foreground">
                    {t('order.paymentMethod')}
                  </h2>

                  {order.total_amount > 0 && methodsQuery.isError ? (
                    <QueryError onRetry={() => void methodsQuery.refetch()} />
                  ) : order.total_amount > 0 && methodsQuery.isLoading ? (
                    <p role="status" className="text-sm text-secondary">{t('common.loading')}</p>
                  ) : order.total_amount > 0 && paymentMethods.length === 0 ? (
                    <p className="text-sm text-danger">{t('topup.noMethod')}</p>
                  ) : order.total_amount > 0 && (
                    <div className="space-y-2.5">
                      {paymentMethods.map((method) => {
                        const selected = method.id === selectedMethodId;
                        return (
                          <button
                            key={method.id}
                            type="button"
                            aria-pressed={selected}
                            disabled={checkoutMutation.isPending}
                            onClick={() => { setSelectedMethodId(method.id); setGateway(null); }}
                            className={cn(
                              'xb-commerce-choice w-full',
                              !selected && 'bg-surface hover:bg-subtle/60',
                            )}
                          >
                            <span className="flex min-w-0 items-center gap-2.5">
                              {isSafeImageUrl(method.icon) ? (
                                <img
                                  src={method.icon}
                                  alt=""
                                  referrerPolicy="no-referrer"
                                  className="size-5 shrink-0 rounded object-contain"
                                />
                              ) : (
                                <CreditCard className="size-4 shrink-0" aria-hidden="true" />
                              )}
                              <span className="[overflow-wrap:anywhere]">{method.name}</span>
                            </span>
                            <span className="xb-choice-indicator" aria-hidden="true">{selected && <Check size={12} />}</span>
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

                <div className="space-y-2.5 border-t border-border pt-4">
                  <Button
                    type="button"
                    className="xb-commerce-button w-full"
                    disabled={
                      checkoutMutation.isPending ||
                      cancelMutation.isPending ||
                      (order.total_amount > 0 && !activeMethod)
                    }
                    onClick={() => checkoutMutation.mutate({ method: selectedMethodId, payable: estimate })}
                  >
                    {order.total_amount <= 0 ? t('order.settleFree') : t('order.payNow')}
                    <ArrowRight className="size-4 shrink-0 rtl:rotate-180" aria-hidden="true" />
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    className="xb-commerce-button w-full"
                    disabled={cancelMutation.isPending || checkoutMutation.isPending}
                    onClick={() => cancelMutation.mutate(tradeNo)}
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
        open={canPay && qrPayload != null}
        onOpenChange={(open) => {
          if (!open) setGateway(null);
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
                {t('order.amount')}: {formatCents(payableCents, currencySymbol)}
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
