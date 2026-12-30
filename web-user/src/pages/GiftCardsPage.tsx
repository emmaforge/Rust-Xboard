import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Eye, Gift, Search, XCircle } from 'lucide-react';
import { useRef, useState } from 'react';
import { ApiRequestError, apiClient, type Schemas, unwrapEnvelope, unwrapRaw } from '@/api/client';
import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { formatCents, formatDateTime } from '@/lib/format';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';
import { QueryError } from '@/components/ui/query-state';

function formatRewardPairs(
  rewards: Schemas['GiftCardCheckResponse']['reward_preview'],
  currencySymbol: string,
  t: (key: string) => string,
): { label: string; value: string }[] {
  const entries: { label: string; value: string }[] = [];
  if (typeof rewards !== 'object' || rewards === null || Array.isArray(rewards)) {
    return entries;
  }
  // Never surface raw internal field names; only known reward kinds
  // get a label, everything else is a generic reward (nested objects
  // and booleans are not rendered as raw JSON/true).
  for (const [key, raw] of Object.entries(rewards)) {
    if (raw === null || raw === undefined || raw === false || raw === 0) continue;
    if (typeof raw === 'number' && raw < 0) continue;
    if (key === 'balance' && typeof raw === 'number') {
      entries.push({ label: t('gift.reward.balance'), value: formatCents(raw, currencySymbol) });
    } else if (key === 'transfer_enable' && typeof raw === 'number') {
      // Round-5 U5: reward transfer_enable is GB, not bytes.
      entries.push({ label: t('gift.reward.traffic'), value: `${raw} GB` });
    } else if ((key === 'plan_id' || key === 'plan') && typeof raw === 'number') {
      entries.push({ label: t('gift.reward.plan'), value: `#${raw}` });
    } else if (typeof raw === 'string' && raw.trim()) {
      entries.push({ label: t('gift.reward.generic'), value: raw });
    } else if (typeof raw === 'number') {
      entries.push({ label: t('gift.reward.generic'), value: String(raw) });
    }
  }
  return entries;
}

function maskCode(code: string): string {
  if (code.length <= 8) return '••••';
  return `${code.slice(0, 4)}••••${code.slice(-4)}`;
}

export function GiftCardsPage() {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [code, setCode] = useState('');
  const [preview, setPreview] = useState<Schemas['GiftCardCheckResponse'] | null>(null);
  const [page, setPage] = useState(1);
  const [detailId, setDetailId] = useState<number | null>(null);

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });

  const historyQuery = useQuery({
    queryKey: ['user', 'gift-card-history', page],
    queryFn: async () =>
      unwrapRaw(
        await apiClient.GET('/api/v1/user/gift-card/history', {
          params: { query: { page, per_page: 10 } },
        }),
      ),
  });

  const detailQuery = useQuery({
    queryKey: ['user', 'gift-card-detail', detailId],
    queryFn: async () => {
      if (detailId === null) {
        throw new ApiRequestError('Record does not exist');
      }
      return unwrapEnvelope(
        await apiClient.GET('/api/v1/user/gift-card/detail', {
          params: { query: { id: detailId } },
        }),
      );
    },
    enabled: detailId !== null,
  });

  // Round-5 U5: preview/redeem bind to the initiating code; a
  // result landing after the input changed is dropped, and redeem
  // uses the previewed code so preview and redemption match.
  const codeRef = useRef('');
  codeRef.current = code.trim();
  const checkMutation = useMutation({
    mutationFn: async (vars: { code: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/gift-card/check', {
          body: { code: vars.code },
        }),
      ),
    onSuccess: (res, vars) => {
      if (codeRef.current !== vars.code) return;
      setPreview(res);
    },
    onError: (err, vars) => {
      if (codeRef.current !== vars.code) return;
      setPreview(null);
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Gift card does not exist'),
      );
    },
  });

  const redeemMutation = useMutation({
    mutationFn: async (vars: { code: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/gift-card/redeem', {
          body: { code: vars.code },
        }),
      ),
    onSuccess: (res, vars) => {
      setCode((cur) => (cur.trim() === vars.code ? '' : cur));
      // C15-P2-9 (`round15_snapshot_clear`): only drop the
      // preview that belongs to the redeemed code.
      setPreview((cur) => (cur?.code_info.code === vars.code ? null : cur));
      void queryClient.invalidateQueries({ queryKey: ['user', 'gift-card-history'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'subscribe'] });
      toast.success(res.message ? t(res.message) : t('gift.redeemSuccess'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Gift card redemption failed'),
      );
    },
  });

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const records = historyQuery.data?.data ?? [];
  const pagination = historyQuery.data?.pagination;

  return (
    <div className="space-y-6">
      <div>
        <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('gift.title')}</h1>
        <p className="mt-1 text-sm text-secondary">{t('gift.subtitle')}</p>
      </div>

      {/* Redemption Box */}
      <section className="xb-surface rounded-2xl p-6 space-y-5">
        <div className="flex flex-col gap-2.5 sm:flex-row">
          <Input
            value={code}
            onChange={(e) => {
              setCode(e.target.value);
              if (preview && e.target.value.trim() !== preview.code_info.code) {
                setPreview(null);
              }
            }}
            placeholder={t('gift.inputPlaceholder')}
            className="flex-1 font-mono placeholder:font-sans"
          />
          <div className="flex items-center gap-2">
            <Button
              type="button"
              variant="outline"
              disabled={!code.trim() || checkMutation.isPending}
              onClick={() => checkMutation.mutate({ code: code.trim() })}
            >
              <Search className="h-4 w-4" />
              <span>{t('gift.previewBtn')}</span>
            </Button>
            <Button
              type="button"
              disabled={
                !code.trim() ||
                redeemMutation.isPending ||
                checkMutation.isPending ||
                (preview !== null && !preview.can_redeem)
              }
              onClick={() => {
                const redeemCode = preview?.code_info.code ?? code.trim();
                const summary = preview
                  ? formatRewardPairs(preview.reward_preview, currencySymbol, t)
                      .map((e) => `${e.label}: ${e.value}`)
                      .join('\n')
                  : '';
                if (
                  window.confirm(
                    summary ? `${t('gift.redeemBtn')}\n${summary}` : t('gift.redeemBtn'),
                  )
                ) {
                  redeemMutation.mutate({ code: redeemCode });
                }
              }}
            >
              <Gift className="h-4 w-4" />
              <span>{t('gift.redeemBtn')}</span>
            </Button>
          </div>
        </div>

        {/* Preview Panel */}
        {preview && (
          <div className="rounded-lg border border-border bg-subtle/40 p-4 space-y-3">
            <div className="flex flex-wrap items-start justify-between gap-2">
              <div>
                <p className="text-xs text-secondary">{t('gift.checkFirst')}</p>
                <h3 className="mt-0.5 text-base font-semibold text-foreground">
                  {preview.code_info.template.name}
                </h3>
                {preview.code_info.template.description && (
                  <p className="mt-0.5 text-xs text-secondary">
                    {preview.code_info.template.description}
                  </p>
                )}
              </div>

              <span className="inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium bg-surface border border-border">
                {preview.can_redeem ? (
                  <>
                    <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                    <span className="text-success">{t('gift.canRedeem')}</span>
                  </>
                ) : (
                  <>
                    <XCircle className="h-3.5 w-3.5 text-danger" />
                    <span className="text-danger">{t('gift.cannotRedeem')}</span>
                  </>
                )}
              </span>
            </div>

            {preview.reason && !preview.can_redeem && (
              <p className="text-xs text-danger">{t(preview.reason)}</p>
            )}

            {preview.conditions && preview.conditions.length > 0 && (
              <div>
                <p className="text-xs font-medium text-secondary">
                  {t('gift.conditionsTitle')}
                </p>
                <ul className="mt-1 space-y-0.5">
                  {preview.conditions.map((line) => (
                    <li key={line} className="text-xs text-secondary">
                      • {line}
                    </li>
                  ))}
                </ul>
              </div>
            )}

            <div className="flex flex-wrap gap-2 pt-1">
              <span className="rounded bg-surface px-2.5 py-1 text-xs text-secondary border border-border tabular-nums">
                {t('gift.usageQuota', {
                  used: preview.code_info.usage_count,
                  max: preview.code_info.max_usage,
                })}
              </span>
              {formatRewardPairs(preview.reward_preview, currencySymbol, t).map((pair) => (
                <span
                  key={pair.label}
                  className="rounded bg-brand-soft px-2.5 py-1 text-xs font-medium text-brand tabular-nums"
                >
                  {pair.label}: {pair.value}
                </span>
              ))}
            </div>
          </div>
        )}
      </section>

      {/* Redemption History */}
      <section className="xb-surface rounded-2xl p-6">
        <h2 className="mb-4 text-base font-bold text-foreground">{t('gift.historyTitle')}</h2>

        {historyQuery.isError && !historyQuery.data ? (
          <QueryError onRetry={() => void historyQuery.refetch()} />
        ) : historyQuery.isLoading ? (
          <p className="py-6 text-sm text-secondary">{t('common.loading')}</p>
        ) : records.length === 0 ? (
          <p className="py-8 text-center text-sm text-secondary">{t('common.empty')}</p>
        ) : (
          <>
            <div className="overflow-x-auto">
              <table className="w-full text-start text-sm">
                <thead>
                  <tr className="border-b border-border text-xs font-medium text-secondary">
                    <th className="pb-2.5 pe-4">{t('gift.title')}</th>
                    <th className="pb-2.5 pe-4">{t('gift.code')}</th>
                    <th className="pb-2.5 pe-4">{t('gift.multiplier')}</th>
                    <th className="pb-2.5 pe-4">{t('order.createdAt')}</th>
                    <th className="pb-2.5 text-end">{t('common.actions')}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border tabular-nums">
                  {records.map((rec) => (
                    <tr key={rec.id}>
                      <td className="py-3 pe-4">
                        <span className="font-medium text-foreground">{rec.template_name}</span>
                        <span className="ms-2 rounded bg-subtle px-1.5 py-0.5 text-xs text-secondary">
                          {rec.template_type_name}
                        </span>
                      </td>
                      <td className="py-3 pe-4 font-mono text-xs text-secondary">{maskCode(rec.code)}</td>
                      <td className="py-3 pe-4 text-secondary">{String(rec.multiplier_applied)}x</td>
                      <td className="py-3 pe-4 text-xs text-secondary">
                        {formatDateTime(rec.created_at)}
                      </td>
                      <td className="py-3 text-end">
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          onClick={() => setDetailId(rec.id)}
                        >
                          <Eye className="h-3.5 w-3.5" />
                          <span>{t('dash.viewNotice')}</span>
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>

            {pagination && pagination.last_page > 1 && (
              <div className="mt-4 flex items-center justify-between border-t border-border pt-4 text-xs text-secondary tabular-nums">
                <span>
                  {t('common.pageInfo', {
                    current: pagination.current_page,
                    total: pagination.last_page,
                  })}
                </span>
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
                    disabled={page >= pagination.last_page}
                    onClick={() => setPage((p) => Math.min(pagination.last_page, p + 1))}
                  >
                    {t('common.nextPage')}
                  </Button>
                </div>
              </div>
            )}
          </>
        )}
      </section>

      {/* Usage Record Detail Modal */}
      <Dialog
        open={detailId !== null}
        onOpenChange={(open) => {
          if (!open) setDetailId(null);
        }}
      >
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('gift.detailTitle')}</DialogTitle>
            <DialogDescription className="font-mono">
              {detailQuery.data?.code ? maskCode(detailQuery.data.code) : ''}
            </DialogDescription>
          </DialogHeader>

          {detailQuery.isError && !detailQuery.data ? (
            <QueryError onRetry={() => void detailQuery.refetch()} />
          ) : detailQuery.isLoading || !detailQuery.data ? (
            <p className="py-4 text-sm text-secondary">{t('common.loading')}</p>
          ) : (
            <div className="space-y-4 text-sm">
              <div className="grid grid-cols-2 gap-3">
                <div>
                  <span className="text-xs text-secondary">{t('gift.title')}</span>
                  <p className="mt-0.5 font-medium text-foreground">
                    {detailQuery.data.template.name}
                  </p>
                </div>
                <div>
                  <span className="text-xs text-secondary">{t('order.createdAt')}</span>
                  <p className="mt-0.5 text-foreground tabular-nums">
                    {formatDateTime(detailQuery.data.created_at)}
                  </p>
                </div>
              </div>

              <div className="flex flex-wrap gap-2 border-t border-border pt-3">
                {formatRewardPairs(detailQuery.data.rewards_given, currencySymbol, t).map((pair) => (
                  <span
                    key={pair.label}
                    className="rounded-md bg-brand-soft px-2.5 py-1 text-xs font-medium text-brand tabular-nums"
                  >
                    {pair.label}: {pair.value}
                  </span>
                ))}
              </div>
            </div>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
