import { useLayoutEffect, useRef, useState } from 'react';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { apiClient, ApiRequestError, type Schemas, unwrapEnvelope, unwrapRaw } from '@/api/client';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';
import { isSafeHttpsUrl } from './safeUrl';

export function checkoutKey(prefix: string) {
  return typeof crypto !== 'undefined' && 'randomUUID' in crypto
    ? crypto.randomUUID()
    : `${prefix}-${Date.now()}-${Math.random().toString(36).slice(2)}`;
}

export async function checkout(trade_no: string, method: number | null, idempotency_key: string) {
  return unwrapRaw(await apiClient.POST('/api/v1/user/order/checkout', {
    body: { trade_no, method, idempotency_key },
  }));
}

function usePaymentError() {
  const { t } = useI18n();
  const toast = useToast();
  return (err?: unknown) => toast.error(
    err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
  );
}

type Gateway = { qrPayload: string | null; redirectPayUrl: string | null; payable: number };

export function useGateway() {
  const [gateway, setGateway] = useState<Gateway | null>(null);
  const onError = usePaymentError();
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  function present(res: Schemas['PaymentPayResult'], estimate: number) {
    if (!mounted.current) return;
    // A cached checkout can predate a fee change. Keep its amount and destination together.
    const payable = res.payable_cents ?? estimate;
    if (res.type === 0 && typeof res.data === 'string' && res.data.length <= 8192) {
      setGateway({ qrPayload: res.data, redirectPayUrl: null, payable });
    } else if (res.type === 1 && typeof res.data === 'string' && isSafeHttpsUrl(res.data)) {
      setGateway({ qrPayload: null, redirectPayUrl: res.data, payable });
      window.open(res.data, '_blank', 'noopener,noreferrer');
    } else {
      onError();
    }
  }
  return { gateway, setGateway, present, onError };
}

export function useCancelOrder() {
  const queryClient = useQueryClient();
  const onError = usePaymentError();
  return useMutation({
    mutationFn: async (trade_no: string) => {
      const ok = unwrapEnvelope(await apiClient.POST('/api/v1/user/order/cancel', { body: { trade_no } }));
      if (!ok) throw new Error('Cancellation was not confirmed');
    },
    onSuccess: async (_, tradeNo) => {
      // Discard any pending status read started before the cancellation committed.
      for (const key of ['order-check', 'topup-check']) {
        const queryKey = ['user', key, tradeNo];
        await queryClient.cancelQueries({ queryKey });
        queryClient.setQueryData(queryKey, 2);
      }
      void queryClient.invalidateQueries({ queryKey: ['user', 'order', tradeNo] });
      for (const key of ['orders', 'stat', 'info']) {
        void queryClient.invalidateQueries({ queryKey: ['user', key] });
      }
    },
    onError,
  });
}
