import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { ArrowRight, Wallet, XCircle } from 'lucide-react';
import { useMemo, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { SegmentedControl } from '@/components/ui/controls';
import { formatCents, formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { QueryError } from '@/components/ui/query-state';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

function statusBadgeClass(status: number): string {
  switch (status) {
    case 0:
      return 'bg-warning/15 text-warning';
    case 1:
      return 'bg-brand-soft text-brand';
    case 3:
      return 'bg-success/15 text-success';
    default:
      return 'bg-subtle text-secondary';
  }
}

export function OrdersPage() {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();
  const [statusFilter, setStatusFilter] = useState<string>('ALL');

  const numericStatus = statusFilter === 'ALL' ? null : Number(statusFilter);

  const statusOptions = useMemo(
    () => [
      { value: 'ALL', label: t('common.all') },
      { value: '0', label: t('order.status.0') },
      { value: '1', label: t('order.status.1') },
      { value: '3', label: t('order.status.3') },
      { value: '2', label: t('order.status.2') },
      { value: '4', label: t('order.status.4') },
      { value: '5', label: t('order.status.5') },
    ],
    [t],
  );

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });

  const ordersQuery = useQuery({
    queryKey: ['user', 'orders', numericStatus],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v1/user/order/fetch', {
          params: {
            query: numericStatus !== null ? { status: numericStatus } : undefined,
          },
        }),
      ),
  });

  const cancelMutation = useMutation({
    mutationFn: async (tradeNo: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/order/cancel', {
          body: { trade_no: tradeNo },
        }),
      ),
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

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const orders = ordersQuery.data ?? [];

  return (
    <div className="space-y-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('order.title')}</h1>

        <div className="flex items-center gap-3">
          <Button asChild size="sm">
            <Link to="/topup">
              <Wallet className="h-4 w-4" />
              <span>{t('topup.title')}</span>
            </Link>
          </Button>
          <SegmentedControl
            options={statusOptions}
            value={statusFilter}
            onChange={setStatusFilter}
          />
        </div>
      </div>

      {ordersQuery.isError && !ordersQuery.data ? (
        <QueryError onRetry={() => void ordersQuery.refetch()} />
      ) : ordersQuery.isLoading ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : orders.length === 0 ? (
        <div className="xb-surface rounded-2xl p-10 text-center text-sm text-secondary">
          {t('common.empty')}
        </div>
      ) : (
        <div className="xb-surface overflow-hidden rounded-2xl">
          <div className="overflow-x-auto">
            <table className="w-full text-start text-sm">
              <thead>
                <tr className="border-b border-border bg-subtle/45 text-xs font-medium text-secondary">
                  <th className="px-5 py-3.5">{t('order.tradeNo')}</th>
                  <th className="px-5 py-3.5">{t('dash.currentPlan')}</th>
                  <th className="px-5 py-3.5">{t('order.period')}</th>
                  <th className="px-5 py-3.5">{t('order.amount')}</th>
                  <th className="px-5 py-3.5">{t('order.status')}</th>
                  <th className="px-5 py-3.5">{t('order.createdAt')}</th>
                  <th className="px-5 py-3.5 text-end">{t('common.actions')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border/75 tabular-nums">
                {orders.map((order) => (
                  <tr
                    key={order.trade_no}
                    className="hover:bg-subtle/35 transition-colors duration-150"
                  >
                    <td className="px-5 py-3.5 font-mono text-xs text-foreground">
                      {order.trade_no}
                    </td>
                    <td className="px-5 py-3.5">
                      <span className="font-semibold text-foreground">
                        {order.type === 5
                          ? t('order.type.5')
                          : (order.plan?.name ?? `#${order.plan_id}`)}
                      </span>
                      {order.type !== 5 && (
                        <span className="ms-2 text-xs text-secondary">
                          · {t(`order.type.${order.type}`)}
                        </span>
                      )}
                    </td>
                    <td className="px-5 py-3.5 text-secondary">
                      {order.type === 5 ? '—' : t(`plan.period.${order.period}`)}
                    </td>
                    <td className="px-5 py-3.5 font-semibold text-foreground">
                      {formatCents(order.total_amount, currencySymbol)}
                    </td>
                    <td className="px-5 py-3.5">
                      <span
                        className={cn(
                          'inline-flex rounded-lg px-2.5 py-0.5 text-xs font-medium',
                          statusBadgeClass(order.status),
                        )}
                      >
                        {t(`order.status.${order.status}`)}
                      </span>
                    </td>
                    <td className="px-5 py-3.5 text-xs text-secondary whitespace-nowrap">
                      {formatDateTime(order.created_at)}
                    </td>
                    <td className="px-5 py-3.5 text-end whitespace-nowrap">
                      <div className="inline-flex items-center gap-2">
                        <Button asChild variant="outline" size="sm">
                          <Link
                            to="/orders/$tradeNo"
                            params={{ tradeNo: order.trade_no }}
                          >
                            <span>{t('order.viewDetail')}</span>
                            <ArrowRight className="h-3.5 w-3.5 rtl:rotate-180" />
                          </Link>
                        </Button>
                        {order.status === 0 && (
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            disabled={cancelMutation.isPending}
                            onClick={() => {
                              if (window.confirm(t('order.cancelOrder'))) {
                                cancelMutation.mutate(order.trade_no);
                              }
                            }}
                          >
                            <XCircle className="h-3.5 w-3.5" />
                            <span>{t('order.cancelOrder')}</span>
                          </Button>
                        )}
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      )}
    </div>
  );
}
