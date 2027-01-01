import { type QueryClient } from '@tanstack/react-query';
import { adminPathParams, apiClient, ApiRequestError, unwrapEnvelope } from './client';
import { parseYuanToCents } from '@/lib/format';

export const ORDER_STATUS_LABELS: Record<number, string> = {
  0: 'orders.k001',
  1: 'orders.k002',
  2: 'orders.k003',
  3: 'orders.k004',
  4: 'orders.k005',
  5: 'orders.k051',
};

export const ORDER_TYPE_LABELS: Record<number, string> = {
  1: 'orders.k006',
  2: 'orders.k007',
  3: 'orders.k008',
  4: 'orders.k009',
  5: 'orders.k048',
};

export async function assignOrder(
  email: string, planId: string, period: string, amountYuan: string, failure: string,
) {
  const total = parseYuanToCents(amountYuan);
  const plan = Number(planId);
  if (!email.trim() || !Number.isSafeInteger(plan) || plan <= 0 || total === null || total < 0) {
    throw new ApiRequestError(failure);
  }
  const tradeNo = unwrapEnvelope(
    await apiClient.POST('/api/v2/{secure_path}/order/assign', {
      params: { path: adminPathParams() },
      body: { email: email.trim(), plan_id: plan, period, total_amount: total },
    }),
  );
  if (typeof tradeNo !== 'string' || !tradeNo.trim()) throw new ApiRequestError(failure);
  return tradeNo;
}

export async function refreshOrders(client: QueryClient) {
  await Promise.all(['orders', 'order-detail', 'user-orders'].map(key =>
    client.invalidateQueries({ queryKey: ['admin', key] }),
  ));
}
