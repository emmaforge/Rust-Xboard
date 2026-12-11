import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import {
  ArrowLeft,
  CheckCircle2,
  ExternalLink,
  Loader2,
  QrCode,
  Wallet,
  XCircle,
} from 'lucide-react';
import { QRCodeSVG } from 'qrcode.react';
import { useEffect, useMemo, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope, unwrapRaw } from '@/api/client';
import { Button } from '@/components/ui/button';
import { formatCents } from '@/lib/format';
import { cn } from '@/lib/utils';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

const QUICK_AMOUNTS_YUAN = [10, 50, 100, 200, 500] as const;
const MIN_YUAN = 1;
const MAX_YUAN = 10_000;

// "Completed" is toasted at most once per tradeNo per SPA session: the
// poll effect re-runs on remount / dep changes, and a remount can observe
// an already-completed order — that is not a new completion.
const toastedCompletedTradeNos = new Set<string>();

/** Parses a yuan input string to integer cents, or null when invalid. */
function parseYuanToCents(value: string): number | null {
  const trimmed = value.trim();
  if (!/^\d+(\.\d{1,2})?$/.test(trimmed)) return null;
  const cents = Math.round(Number.parseFloat(trimmed) * 100);
  if (!Number.isFinite(cents) || cents < MIN_YUAN * 100 || cents > MAX_YUAN * 100) return null;
  return cents;
}

export function TopupPage() {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [amountYuan, setAmountYuan] = useState('');
  const [amountTouched, setAmountTouched] = useState(false);
  const [selectedMethodId, setSelectedMethodId] = useState<number | null>(null);
  const [tradeNo, setTradeNo] = useState<string | null>(null);
  const [qrPayload, setQrPayload] = useState<string | null>(null);
  const [redirectPayUrl, setRedirectPayUrl] = useState<string | null>(null);

  const amountCents = useMemo(() => parseYuanToCents(amountYuan), [amountYuan]);
  const amountError = amountTouched && amountCents === null;

  const userInfoQuery = useQuery({
    queryKey: ['user', 'info'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/info')),
  });
  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });
  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';

  const methodsQuery = useQuery({
    queryKey: ['user', 'payment-methods'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/order/getPaymentMethod')),
  });
  const paymentMethods = methodsQuery.data ?? [];

  useEffect(() => {
    if (selectedMethodId !== null) return;
    if (paymentMethods[0]) setSelectedMethodId(paymentMethods[0].id);
  }, [paymentMethods, selectedMethodId]);

  const activeMethod = useMemo(
    () => paymentMethods.find((m) => m.id === selectedMethodId) ?? null,
    [paymentMethods, selectedMethodId],
  );

  const handlingFeeCents = useMemo(() => {
    if (amountCents === null || !activeMethod) return 0;
    const fixed = activeMethod.handling_fee_fixed ?? 0;
    const pct = Number(activeMethod.handling_fee_percent ?? 0);
    const pctFee =
      Number.isFinite(pct) && pct > 0 ? Math.round((amountCents * pct) / 100) : 0;
    return fixed + pctFee;
  }, [activeMethod, amountCents]);

  const payableCents = (amountCents ?? 0) + handlingFeeCents;

  // Poll the top-up order status while it is pending (0) or activating (1).
  // Terminal statuses (2 cancelled, 3 completed) stop the polling.
  const checkQuery = useQuery({
    queryKey: ['user', 'topup-check', tradeNo],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v1/user/order/check', {
          params: { query: { trade_no: tradeNo ?? '' } },
        }),
      ),
    enabled: tradeNo !== null,
    // In @tanstack/query v5.108 the function form receives the Query
    // object; its latest data decides whether polling continues.
    refetchInterval: (query) =>
      tradeNo !== null && query.state.data !== 3 && query.state.data !== 2
        ? 3000
        : false,
  });
  const orderStatus = checkQuery.data;

  useEffect(() => {
    if (orderStatus === 3 && tradeNo !== null && !toastedCompletedTradeNos.has(tradeNo)) {
      toastedCompletedTradeNos.add(tradeNo);
      setQrPayload(null);
      void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
      toast.success(t('topup.successTitle'));
    }
  }, [orderStatus, queryClient, t, toast, tradeNo]);

  const payMutation = useMutation({
    mutationFn: async () => {
      if (amountCents === null) throw new Error('invalid amount');
      const createdTradeNo = unwrapEnvelope(
        await apiClient.POST('/api/v1/user/order/topup', {
          body: { amount_cents: amountCents },
        }),
      );
      const res = unwrapRaw(
        await apiClient.POST('/api/v1/user/order/checkout', {
          body: { trade_no: createdTradeNo, method: selectedMethodId },
        }),
      ) as { type: number; data: unknown };
      return { tradeNo: createdTradeNo, res };
    },
    onSuccess: ({ tradeNo: createdTradeNo, res }) => {
      setTradeNo(createdTradeNo);
      if (res.type === -1) {
        // Zero-amount (cannot happen: minimum is ¥1) — treat as completed.
        // Mark toasted so the status poll below does not toast a second time.
        toastedCompletedTradeNos.add(createdTradeNo);
        void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
        toast.success(t('topup.successTitle'));
        return;
      }
      if (res.type === 0 && typeof res.data === 'string') {
        setQrPayload(res.data);
        return;
      }
      if (res.type === 1 && typeof res.data === 'string') {
        setRedirectPayUrl(res.data);
        window.open(res.data, '_blank', 'noopener,noreferrer');
      }
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const cancelMutation = useMutation({
    mutationFn: async () => {
      if (!tradeNo) throw new Error('no order');
      return unwrapEnvelope(
        await apiClient.POST('/api/v1/user/order/cancel', {
          body: { trade_no: tradeNo },
        }),
      );
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const resetToAmount = () => {
    setTradeNo(null);
    setQrPayload(null);
    setRedirectPayUrl(null);
    setAmountYuan('');
    setAmountTouched(false);
  };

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
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('topup.title')}</h1>
        </div>
      </div>

      <p className="text-sm text-secondary">{t('topup.subtitle')}</p>

      {/* Current balance */}
      <div className="xb-surface flex items-center justify-between rounded-2xl p-5">
        <div>
          <p className="text-xs font-medium text-secondary">{t('topup.currentBalance')}</p>
          <p className="mt-1 font-[var(--font-display)] text-2xl font-bold text-foreground tabular-nums">
            {formatCents(userInfoQuery.data?.balance ?? 0, currencySymbol)}
          </p>
        </div>
        <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-brand-soft text-brand">
          <Wallet className="h-4.5 w-4.5" />
        </div>
      </div>

      {orderStatus === 3 && tradeNo ? (
        <div className="xb-surface space-y-4 rounded-2xl p-6 text-center">
          <CheckCircle2 className="mx-auto h-12 w-12 text-success" />
          <h2 className="text-lg font-bold text-foreground">{t('topup.successTitle')}</h2>
          <p className="text-sm text-secondary">
            {t('topup.successDesc', {
              amount: formatCents(amountCents ?? 0, currencySymbol),
              balance: formatCents(userInfoQuery.data?.balance ?? 0, currencySymbol),
            })}
          </p>
          <p className="font-mono text-xs text-secondary">
            {t('topup.orderNo')}: {tradeNo}
          </p>
          <div className="flex flex-wrap items-center justify-center gap-3 pt-2">
            <Button asChild>
              <Link to="/plans">{t('nav.plans')}</Link>
            </Button>
            <Button asChild variant="outline">
              <Link to="/orders/$tradeNo" params={{ tradeNo }}>
                {t('topup.viewOrder')}
              </Link>
            </Button>
            <Button type="button" variant="ghost" onClick={resetToAmount}>
              {t('topup.retry')}
            </Button>
          </div>
        </div>
      ) : orderStatus === 2 && tradeNo ? (
        <div className="xb-surface space-y-4 rounded-2xl p-6 text-center">
          <XCircle className="mx-auto h-12 w-12 text-danger" />
          <h2 className="text-lg font-bold text-foreground">{t('topup.cancelledTitle')}</h2>
          <p className="text-sm text-secondary">{t('topup.cancelledDesc')}</p>
          <div className="flex flex-wrap items-center justify-center gap-3 pt-2">
            <Button type="button" onClick={resetToAmount}>
              {t('topup.retry')}
            </Button>
            <Button asChild variant="outline">
              <Link to="/orders/$tradeNo" params={{ tradeNo }}>
                {t('topup.viewOrder')}
              </Link>
            </Button>
          </div>
        </div>
      ) : tradeNo ? (
        <div className="xb-surface space-y-5 rounded-2xl p-6">
          <div className="flex items-center gap-3">
            <Loader2 className="h-5 w-5 animate-spin text-brand" />
            <div>
              <h2 className="font-bold text-foreground">{t('topup.waitingPay')}</h2>
              <p className="font-mono text-xs text-secondary">
                {t('topup.orderNo')}: {tradeNo}
              </p>
            </div>
          </div>

          {qrPayload ? (
            <div className="flex flex-col items-center gap-3">
              <p className="text-sm font-medium text-foreground">{t('topup.scanToPay')}</p>
              <div className="rounded-2xl bg-white p-4">
                <QRCodeSVG value={qrPayload} size={192} />
              </div>
              <p className="text-sm font-semibold text-foreground tabular-nums">
                {t('topup.payable')}: {formatCents(payableCents, currencySymbol)}
              </p>
            </div>
          ) : redirectPayUrl ? (
            <div className="space-y-3 text-center">
              <p className="text-sm text-secondary">{t('topup.payUrlOpened')}</p>
              <p className="text-sm font-semibold text-foreground tabular-nums">
                {t('topup.payable')}: {formatCents(payableCents, currencySymbol)}
              </p>
              <Button asChild>
                <a href={redirectPayUrl} target="_blank" rel="noopener noreferrer">
                  <ExternalLink className="h-4 w-4" />
                  <span>{t('topup.openPayPage')}</span>
                </a>
              </Button>
            </div>
          ) : (
            <p className="text-sm text-secondary">{t('topup.waitingPay')}</p>
          )}

          <div className="flex flex-wrap gap-3 border-t border-border pt-4">
            <Button
              type="button"
              variant="outline"
              disabled={cancelMutation.isPending}
              onClick={() => cancelMutation.mutate()}
            >
              {t('topup.cancelOrder')}
            </Button>
            <Button asChild variant="ghost">
              <Link to="/orders/$tradeNo" params={{ tradeNo }}>
                {t('topup.viewOrder')}
              </Link>
            </Button>
          </div>
        </div>
      ) : (
        <div className="xb-surface space-y-6 rounded-2xl p-6">
          {/* Step 1: amount */}
          <div className="space-y-3">
            <label
              htmlFor="topup-amount"
              className="text-sm font-medium text-foreground"
            >
              {t('topup.amountLabel')}
            </label>
            <div className="relative">
              <span className="pointer-events-none absolute start-4 top-1/2 -translate-y-1/2 text-lg font-semibold text-secondary">
                {currencySymbol}
              </span>
              <input
                id="topup-amount"
                type="text"
                inputMode="decimal"
                autoComplete="off"
                placeholder="50.00"
                value={amountYuan}
                onChange={(e) => setAmountYuan(e.target.value)}
                onBlur={() => setAmountTouched(true)}
                className={cn(
                  'w-full rounded-xl border bg-surface py-3 pe-4 ps-10 text-lg font-semibold text-foreground tabular-nums outline-none transition-colors placeholder:text-muted focus:border-brand',
                  amountError ? 'border-danger' : 'border-border',
                )}
              />
            </div>
            <p className={cn('text-xs', amountError ? 'text-danger' : 'text-secondary')}>
              {amountError ? t('topup.amountInvalid') : t('topup.amountHint')}
            </p>
            <div className="flex flex-wrap gap-2">
              {QUICK_AMOUNTS_YUAN.map((v) => (
                <Button
                  key={v}
                  type="button"
                  variant={amountYuan === String(v) ? 'default' : 'outline'}
                  size="sm"
                  onClick={() => {
                    setAmountYuan(String(v));
                    setAmountTouched(true);
                  }}
                >
                  {currencySymbol}
                  {v}
                </Button>
              ))}
            </div>
          </div>

          {/* Step 2: payment method */}
          <div className="space-y-3">
            <p className="text-sm font-medium text-foreground">{t('topup.methodLabel')}</p>
            {methodsQuery.isLoading ? (
              <p className="text-sm text-secondary">{t('common.loading')}</p>
            ) : paymentMethods.length === 0 ? (
              <p className="text-sm text-danger">{t('topup.noMethod')}</p>
            ) : (
              <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                {paymentMethods.map((m) => (
                  <button
                    key={m.id}
                    type="button"
                    onClick={() => setSelectedMethodId(m.id)}
                    className={cn(
                      'flex items-center justify-between rounded-xl border px-4 py-3 text-start transition-colors',
                      selectedMethodId === m.id
                        ? 'border-brand bg-brand-soft/40'
                        : 'border-border bg-surface hover:border-brand/60',
                    )}
                  >
                    <span className="text-sm font-medium text-foreground">{m.name}</span>
                    <span className="text-xs text-secondary">{m.payment}</span>
                  </button>
                ))}
              </div>
            )}
          </div>

          {/* Summary + pay */}
          <div className="space-y-2 border-t border-border pt-4 text-sm tabular-nums">
            <div className="flex items-center justify-between text-secondary">
              <span>{t('topup.amountLabel')}</span>
              <span>{formatCents(amountCents ?? 0, currencySymbol)}</span>
            </div>
            <div className="flex items-center justify-between text-secondary">
              <span>{t('topup.handlingFee')}</span>
              <span>{formatCents(handlingFeeCents, currencySymbol)}</span>
            </div>
            <div className="flex items-center justify-between text-base font-bold text-foreground">
              <span>{t('topup.payable')}</span>
              <span>{formatCents(payableCents, currencySymbol)}</span>
            </div>
          </div>

          <Button
            type="button"
            className="w-full"
            size="lg"
            disabled={
              amountCents === null ||
              selectedMethodId === null ||
              paymentMethods.length === 0 ||
              payMutation.isPending
            }
            onClick={() => payMutation.mutate()}
          >
            {payMutation.isPending ? (
              <>
                <Loader2 className="h-4 w-4 animate-spin" />
                <span>{t('topup.creating')}</span>
              </>
            ) : (
              <span>{t('topup.createAndPay')}</span>
            )}
          </Button>
          <p className="flex items-center gap-1.5 text-xs text-secondary">
            <QrCode className="h-3.5 w-3.5" />
            <span>{t('topup.payHint')}</span>
          </p>
        </div>
      )}
    </div>
  );
}
