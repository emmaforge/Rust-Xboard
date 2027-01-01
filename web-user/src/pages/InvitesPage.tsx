import { useCommConfig } from '@/api/queries';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeftRight, Copy, Landmark, Plus } from 'lucide-react';
import { type FormEvent, useEffect, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope, unwrapRaw, unwrapSuccess } from '@/api/client';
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
import { QueryError } from '@/components/ui/query-state';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

const PAGE_SIZE = 10;
const WITHDRAW_MINIMUM_RE = /^The current required minimum withdrawal commission is (-?[0-9]{1,19})$/;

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

  const commConfigQuery = useCommConfig();

  const inviteQuery = useQuery({
    queryKey: ['user', 'invite'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/invite/fetch')),
  });

  const detailsQuery = useQuery({
    placeholderData: (prev) => prev,
    queryKey: ['user', 'invite-details', page],
    queryFn: async () =>
      unwrapRaw(
        await apiClient.GET('/api/v1/user/invite/details', {
          params: { query: { current: page, page_size: PAGE_SIZE } },
        }),
      ),
  });

  const withdrawMethods = commConfigQuery.data?.withdraw_methods ?? [];
  const withdrawDisabled = commConfigQuery.data?.withdraw_close === 1 || !withdrawMethods.length;
  const validMethod = !!withdrawMethod && withdrawMethods.includes(withdrawMethod);

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const stat = inviteQuery.data?.stat ?? [0, 0, 0, 0, 0];
  const registeredCount = stat[0] ?? 0;
  const settledCommissionCents = stat[1] ?? 0;
  const pendingCommissionCents = stat[2] ?? 0;
  const commissionRatePct = stat[3] ?? 0;
  const availableCommissionCents = stat[4] ?? 0;

  const generateCodeMutation = useMutation({
    mutationFn: async () => unwrapSuccess(await apiClient.GET('/api/v1/user/invite/save')),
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
    mutationFn: async (amountInput: string) => {
      const cents = parseYuanToCents(amountInput);
      if (!cents || cents <= 0 || cents > availableCommissionCents) {
        throw new ApiRequestError('The transfer amount parameter is wrong');
      }
      unwrapSuccess(
        await apiClient.POST('/api/v1/user/transfer', {
          body: { transfer_amount: cents },
        }),
      );
    },
    onSuccess: (_data, amountInput) => {
      if (transferAmountInput === amountInput) setTransferOpen(false);
      setTransferAmountInput((prev) => (prev === amountInput ? '' : prev));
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
    mutationFn: async (vars: { method: string; account: string }) =>
      unwrapSuccess(
        await apiClient.POST('/api/v1/user/ticket/withdraw', {
          body: {
            withdraw_method: vars.method,
            withdraw_account: vars.account.trim(),
          },
        }),
      ),
    onSuccess: (_data, vars) => {
      if (withdrawAccount === vars.account && withdrawMethod === vars.method) {
        setWithdrawOpen(false);
        setWithdrawAccount('');
      }
      void queryClient.invalidateQueries({ queryKey: ['user', 'invite'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'tickets'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
      toast.success(t('invite.withdrawSubmitted'));
    },
    onError: (err) => {
      if (!(err instanceof ApiRequestError)) {
        toast.error(t('Request failed, please try again later'));
        return;
      }
      const minimum = WITHDRAW_MINIMUM_RE.exec(err.message);
      toast.error(minimum && minimum[0] === err.message
        ? t('The current required minimum withdrawal commission is :limit', { limit: minimum[1] })
        : t(err.message));
    },
  });

  const handleCopyInviteUrl = async (code: string) => {
    const base = window.location.pathname.replace(/\/invites\/?$/, '');
    const inviteUrl = `${window.location.origin}${base}/register?code=${encodeURIComponent(code)}`;
    if (await copyTextToClipboard(inviteUrl)) {
      toast.success(t('common.copied'));
    } else {
      toast.error(t('Request failed, please try again later'));
    }
  };

  // Round-14 C14-P2-7: transfer/withdraw draw on the same
  // commission balance -- one mutex.
  const commissionMutex = useActionMutex();
  const commissionPending = useMutexPendingList(commissionMutex, 'commission', [
    transferMutation.isPending,
    withdrawMutation.isPending,
  ]);

  const handleTransferSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (commissionPending) return;
    const cents = parseYuanToCents(transferAmountInput);
    if (!cents || cents <= 0 || cents > availableCommissionCents) {
      toast.error(t('invite.transferBtn'));
      return;
    }
    if (!window.confirm(`${t('invite.transferBtn')}: ${formatCents(cents, currencySymbol)}`)) return;
    transferMutation.mutate(transferAmountInput);
  };

  const handleWithdrawSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (commissionPending) return;
    if (withdrawDisabled || !validMethod || !withdrawAccount.trim()) return;
    if (
      !window.confirm(
        `${t('invite.withdrawBtn')}: ${formatCents(availableCommissionCents, currencySymbol)}`,
      )
    )
      return;
    withdrawMutation.mutate({ method: withdrawMethod, account: withdrawAccount });
  };

  const codes = inviteQuery.data?.codes ?? [];
  const logs = detailsQuery.data?.data ?? [];
  const totalLogs = detailsQuery.data?.total ?? 0;
  const totalPages = Math.max(1, Math.ceil(totalLogs / PAGE_SIZE));
  useEffect(() => {
    if (page > totalPages) setPage(totalPages);
  }, [page, totalPages]);

  return (
    <div className="space-y-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('invite.title')}</h1>
          <p className="mt-1 text-sm text-secondary">{t('invite.subtitle')}</p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button type="button" disabled={commissionPending} onClick={() => { if (!commissionPending) setTransferOpen(true); }}>
            <ArrowLeftRight className="h-4 w-4" />
            <span>{t('invite.transferBtn')}</span>
          </Button>
          <Button
            type="button"
            variant="outline"
            disabled={commissionPending}
            onClick={() => {
              if (commissionPending) return;
              if (withdrawDisabled) {
                toast.error(t('invite.withdrawClosed'));
                return;
              }
              if (!withdrawMethod) setWithdrawMethod(withdrawMethods[0] ?? '');
              setWithdrawOpen(true);
            }}
          >
            <Landmark className="h-4 w-4" />
            <span>{t('invite.withdrawBtn')}</span>
          </Button>
        </div>
      </div>

      {inviteQuery.isError && !inviteQuery.data && (
        <QueryError onRetry={() => void inviteQuery.refetch()} />
      )}
      {/* 5 Commission Metrics */}
      <div className="grid grid-cols-2 gap-3.5 sm:grid-cols-3 lg:grid-cols-5">
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.availableCommission')}</p>
          <p className="mt-1.5 font-display text-xl font-bold text-brand tabular-nums">
            {formatCents(availableCommissionCents, currencySymbol)}
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.settledCommission')}</p>
          <p className="mt-1.5 font-display text-xl font-bold text-foreground tabular-nums">
            {formatCents(settledCommissionCents, currencySymbol)}
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.pendingCommission')}</p>
          <p className="mt-1.5 font-display text-xl font-bold text-foreground tabular-nums">
            {formatCents(pendingCommissionCents, currencySymbol)}
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5">
          <p className="text-xs text-secondary">{t('invite.commissionRate')}</p>
          <p className="mt-1.5 font-display text-xl font-bold text-foreground tabular-nums">
            {commissionRatePct}%
          </p>
        </div>
        <div className="xb-surface rounded-2xl p-4.5 col-span-2 sm:col-span-1">
          <p className="text-xs text-secondary">{t('invite.registeredCount')}</p>
          <p className="mt-1.5 font-display text-xl font-bold text-foreground tabular-nums">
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

        {inviteQuery.isLoading ? (
          <p className="py-6 text-center text-sm text-secondary">{t('common.loading')}</p>
        ) : codes.length === 0 ? (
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

        {detailsQuery.isError && !detailsQuery.data ? (
          <QueryError onRetry={() => void detailsQuery.refetch()} />
        ) : detailsQuery.isLoading ? (
          <p className="py-6 text-center text-sm text-secondary">{t('common.loading')}</p>
        ) : logs.length === 0 ? (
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
      <Dialog open={transferOpen} onOpenChange={(o) => { if (!o && commissionPending) return; setTransferOpen(o); }}>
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
              disabled={commissionPending || !transferAmountInput.trim()}
            >
              {t('common.confirm')}
            </Button>
          </form>
        </DialogContent>
      </Dialog>

      {/* Commission Withdrawal Modal */}
      <Dialog open={withdrawOpen} onOpenChange={(o) => { if (!o && commissionPending) return; setWithdrawOpen(o); }}>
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
                value={validMethod ? withdrawMethod : ''}
                onChange={(e) => setWithdrawMethod(e.target.value)}
                className="h-10 w-full rounded-lg border border-border bg-surface px-3 text-sm text-foreground focus:border-brand focus:outline-none"
              >
                {!validMethod && <option disabled value="">{t('invite.withdrawMethod')}</option>}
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
                placeholder={t('invite.withdrawAccount')}
              />
            </div>

            {withdrawDisabled && <p role="alert">{t('invite.withdrawClosed')}</p>}
            <Button
              type="submit"
              className="w-full"
              disabled={commissionPending || withdrawDisabled || !validMethod || !withdrawAccount.trim()}
            >
              {t('common.submit')}
            </Button>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
