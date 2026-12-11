import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeftRight, Copy, Landmark, Plus } from 'lucide-react';
import { type FormEvent, useEffect, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope, unwrapRaw } from '@/api/client';
import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatCents, formatDateTime, parseYuanToCents } from '@/lib/format';
import { copyTextToClipboard } from '@/lib/clipboard';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

const PAGE_SIZE = 10;

export function InvitesPage() {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [page, setPage] = useState(1);
  const [transferOpen, setTransferOpen] = useState(false);
  const [transferAmountInput, setTransferAmountInput] = useState('');

  const [withdrawOpen, setWithdrawOpen] = useState(false);
  const [withdrawMethod, setWithdrawMethod] = useState('');
  const [withdrawAccount, setWithdrawAccount] = useState('');

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });

  const inviteQuery = useQuery({
    queryKey: ['user', 'invite'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/invite/fetch')),
  });

  const detailsQuery = useQuery({
    queryKey: ['user', 'invite-details', page],
    queryFn: async () =>
      unwrapRaw(
        await apiClient.GET('/api/v1/user/invite/details', {
          params: { query: { current: page, page_size: PAGE_SIZE } },
        }),
      ),
  });

  const withdrawMethods = commConfigQuery.data?.withdraw_methods ?? [];
  useEffect(() => {
    if (!withdrawMethod && withdrawMethods[0]) {
      setWithdrawMethod(withdrawMethods[0]);
    }
  }, [withdrawMethod, withdrawMethods]);

  const generateCodeMutation = useMutation({
    mutationFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/invite/save')),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['user', 'invite'] });
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const transferMutation = useMutation({
    mutationFn: async () => {
      const cents = parseYuanToCents(transferAmountInput);
      if (!cents) {
        throw new ApiRequestError('The transfer amount parameter is wrong');
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v1/user/transfer', {
          body: { transfer_amount: cents },
        }),
      );
    },
    onSuccess: () => {
      setTransferOpen(false);
      setTransferAmountInput('');
      void queryClient.invalidateQueries({ queryKey: ['user', 'invite'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
      toast.success(t('invite.transferSuccess'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Transfer failed'),
      );
    },
  });

  const withdrawMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/ticket/withdraw', {
          body: {
            withdraw_method: withdrawMethod,
            withdraw_account: withdrawAccount.trim(),
          },
        }),
      ),
    onSuccess: () => {
      setWithdrawOpen(false);
      setWithdrawAccount('');
      void queryClient.invalidateQueries({ queryKey: ['user', 'invite'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'tickets'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
      toast.success(t('invite.withdrawSubmitted'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const handleCopyInviteUrl = async (code: string) => {
    const inviteUrl = `${window.location.origin}/register?code=${encodeURIComponent(code)}`;
    if (await copyTextToClipboard(inviteUrl)) {
      toast.success(t('common.copied'));
    } else {
      toast.error(t('Request failed, please try again later'));
    }
  };

  const handleTransferSubmit = (e: FormEvent) => {
    e.preventDefault();
    transferMutation.mutate();
  };

  const handleWithdrawSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!withdrawMethod || !withdrawAccount.trim()) return;
    withdrawMutation.mutate();
  };

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const stat = inviteQuery.data?.stat ?? [0, 0, 0, 0, 0];
  const registeredCount = stat[0] ?? 0;
  const settledCommissionCents = stat[1] ?? 0;
  const pendingCommissionCents = stat[2] ?? 0;
  const commissionRatePct = stat[3] ?? 0;
  const availableCommissionCents = stat[4] ?? 0;

  const codes = inviteQuery.data?.codes ?? [];
  const logs = detailsQuery.data?.data ?? [];
  const totalLogs = detailsQuery.data?.total ?? 0;
  const totalPages = Math.max(1, Math.ceil(totalLogs / PAGE_SIZE));
  const withdrawDisabled =
    commConfigQuery.data?.withdraw_close === 1 || withdrawMethods.length === 0;

  return (
    <div className="space-y-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('invite.title')}</h1>
          <p className="mt-1 text-sm text-secondary">{t('invite.subtitle')}</p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button type="button" onClick={() => setTransferOpen(true)}>
            <ArrowLeftRight className="h-4 w-4" />
            <span>{t('invite.transferBtn')}</span>
          </Button>
          <Button
            type="button"
            variant="outline"
            onClick={() => {
              if (withdrawDisabled) {
                toast.error(t('invite.withdrawClosed'));
                return;
              }
              setWithdrawOpen(true);
            }}
          >
            <Landmark className="h-4 w-4" />
            <span>{t('invite.withdrawBtn')}</span>
          </Button>
        </div>
      </div>

      {/* 5 Commission Metrics */}
      <div className="grid grid-cols-2 gap-3.5 sm:grid-cols-3 lg:grid-cols-5">
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.availableCommission')}</p>
          <p className="mt-1.5 font-[var(--font-display)] text-xl font-bold text-brand tabular-nums">
            {formatCents(availableCommissionCents, currencySymbol)}
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.settledCommission')}</p>
          <p className="mt-1.5 font-[var(--font-display)] text-xl font-bold text-foreground tabular-nums">
            {formatCents(settledCommissionCents, currencySymbol)}
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.pendingCommission')}</p>
          <p className="mt-1.5 font-[var(--font-display)] text-xl font-bold text-foreground tabular-nums">
            {formatCents(pendingCommissionCents, currencySymbol)}
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.commissionRate')}</p>
          <p className="mt-1.5 font-[var(--font-display)] text-xl font-bold text-foreground tabular-nums">
            {commissionRatePct}%
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5 col-span-2 sm:col-span-1">
          <p className="text-xs text-secondary">{t('invite.registeredCount')}</p>
          <p className="mt-1.5 font-[var(--font-display)] text-xl font-bold text-foreground tabular-nums">
            {registeredCount}
          </p>
        </div>
      </div>

      {/* Invitation Codes Section */}
      <section className="xb-surface rounded-2xl p-6">
        <div className="mb-4 flex items-center justify-between gap-3">
          <h2 className="text-base font-bold text-foreground">{t('invite.myCodes')}</h2>
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={generateCodeMutation.isPending}
            onClick={() => generateCodeMutation.mutate()}
          >
            <Plus className="h-4 w-4" />
            <span>{t('invite.generateCode')}</span>
          </Button>
        </div>

        {codes.length === 0 ? (
          <p className="py-6 text-center text-sm text-secondary">{t('common.empty')}</p>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-start text-sm">
              <thead>
                <tr className="border-b border-border text-xs font-medium text-secondary">
                  <th className="pb-2.5 pe-4">{t('auth.inviteCode')}</th>
                  <th className="pb-2.5 pe-4">{t('invite.pvCount')}</th>
                  <th className="pb-2.5 pe-4">{t('order.createdAt')}</th>
                  <th className="pb-2.5 text-end">{t('common.actions')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border tabular-nums">
                {codes.map((item) => (
                  <tr key={item.code}>
                    <td className="py-3 pe-4 font-mono text-sm font-semibold text-foreground">
                      {item.code}
                    </td>
                    <td className="py-3 pe-4 text-secondary">{item.pv}</td>
                    <td className="py-3 pe-4 text-xs text-secondary">
                      {formatDateTime(item.created_at)}
                    </td>
                    <td className="py-3 text-end">
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        onClick={() => void handleCopyInviteUrl(item.code)}
                      >
                        <Copy className="h-3.5 w-3.5" />
                        <span>{t('invite.copyLink')}</span>
                      </Button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      {/* Commission History Section */}
      <section className="xb-surface rounded-2xl p-6">
        <h2 className="mb-4 text-base font-bold text-foreground">
          {t('invite.commissionLogs')}
        </h2>

        {logs.length === 0 ? (
          <p className="py-6 text-center text-sm text-secondary">{t('common.empty')}</p>
        ) : (
          <>
            <div className="overflow-x-auto">
              <table className="w-full text-start text-sm">
                <thead>
                  <tr className="border-b border-border text-xs font-medium text-secondary">
                    <th className="pb-2.5 pe-4">{t('order.tradeNo')}</th>
                    <th className="pb-2.5 pe-4">{t('invite.orderAmount')}</th>
                    <th className="pb-2.5 pe-4">{t('invite.commissionEarned')}</th>
                    <th className="pb-2.5 text-end">{t('order.createdAt')}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border tabular-nums">
                  {logs.map((log) => (
                    <tr key={log.id}>
                      <td className="py-3 pe-4 font-mono text-xs text-foreground">
                        {log.trade_no}
                      </td>
                      <td className="py-3 pe-4 text-secondary">
                        {formatCents(log.order_amount, currencySymbol)}
                      </td>
                      <td className="py-3 pe-4 font-semibold text-success">
                        +{formatCents(log.get_amount, currencySymbol)}
                      </td>
                      <td className="py-3 text-end text-xs text-secondary">
                        {formatDateTime(log.created_at)}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>

            {totalPages > 1 && (
              <div className="mt-4 flex items-center justify-between border-t border-border pt-4 text-xs text-secondary tabular-nums">
                <span>{t('common.pageInfo', { current: page, total: totalPages })}</span>
                <div className="flex items-center gap-2">
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={page <= 1}
                    onClick={() => setPage((p) => Math.max(1, p - 1))}
                  >
                    {t('common.prevPage')}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={page >= totalPages}
                    onClick={() => setPage((p) => Math.min(totalPages, p + 1))}
                  >
                    {t('common.nextPage')}
                  </Button>
                </div>
              </div>
            )}
          </>
        )}
      </section>

      {/* Transfer Commission to Balance Modal */}
      <Dialog open={transferOpen} onOpenChange={setTransferOpen}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('invite.transferDialogTitle')}</DialogTitle>
            <DialogDescription>{t('invite.transferDialogDesc')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleTransferSubmit} className="space-y-4">
            <div className="flex items-center justify-between rounded-lg bg-subtle px-3.5 py-2.5 text-xs">
              <span className="text-secondary">{t('invite.availableCommission')}</span>
              <span className="font-semibold text-foreground tabular-nums">
                {formatCents(availableCommissionCents, currencySymbol)}
              </span>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="transfer-amount">{t('invite.amountYuan')}</Label>
              <Input
                id="transfer-amount"
                inputMode="decimal"
                required
                value={transferAmountInput}
                onChange={(e) => setTransferAmountInput(e.target.value)}
                placeholder="10.00"
                className="tabular-nums"
              />
            </div>

            <Button
              type="submit"
              className="w-full"
              disabled={transferMutation.isPending || !transferAmountInput.trim()}
            >
              {t('common.confirm')}
            </Button>
          </form>
        </DialogContent>
      </Dialog>

      {/* Commission Withdrawal Modal */}
      <Dialog open={withdrawOpen} onOpenChange={setWithdrawOpen}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('invite.withdrawDialogTitle')}</DialogTitle>
            <DialogDescription className="tabular-nums">
              {t('invite.availableCommission')}:{' '}
              {formatCents(availableCommissionCents, currencySymbol)}
            </DialogDescription>
          </DialogHeader>

          <form onSubmit={handleWithdrawSubmit} className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor="withdraw-method">{t('invite.withdrawMethod')}</Label>
              <select
                id="withdraw-method"
                value={withdrawMethod}
                onChange={(e) => setWithdrawMethod(e.target.value)}
                className="h-10 w-full rounded-lg border border-border bg-surface px-3 text-sm text-foreground focus:border-brand focus:outline-none"
              >
                {withdrawMethods.map((method) => (
                  <option key={method} value={method}>
                    {method}
                  </option>
                ))}
              </select>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="withdraw-account">{t('invite.withdrawAccount')}</Label>
              <Input
                id="withdraw-account"
                required
                value={withdrawAccount}
                onChange={(e) => setWithdrawAccount(e.target.value)}
                placeholder="USDT-TRC20 / Alipay / PayPal..."
              />
            </div>

            <Button
              type="submit"
              className="w-full"
              disabled={withdrawMutation.isPending || !withdrawAccount.trim()}
            >
              {t('common.submit')}
            </Button>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
