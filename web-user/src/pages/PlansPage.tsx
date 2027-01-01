import { useCommConfig } from '@/api/queries';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useNavigate } from '@tanstack/react-router';
import { ArrowRight, Check, Gauge, Layers3, Package, Tag } from 'lucide-react';
import { useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Markdown } from '@/components/Markdown';
import { ApiRequestError, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { useListFilter } from '@/lib/use-list-filter';
import { SegmentedControl } from '@/components/ui/controls';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import {
  formatCents,
  PLAN_PERIOD_KEYS,
  type PlanPeriodKey,
} from '@/lib/format';
import { cn } from '@/lib/utils';
import { QueryError } from '@/components/ui/query-state';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

interface AvailablePeriod {
  key: PlanPeriodKey;
  priceCents: number;
}

function getAvailablePeriods(plan: Schemas['PublicPlanDto']): AvailablePeriod[] {
  const list: AvailablePeriod[] = [];
  for (const key of PLAN_PERIOD_KEYS) {
    const val = plan[key];
    if (typeof val === 'number' && val >= 0) {
      list.push({ key, priceCents: val });
    }
  }
  return list;
}

function available(plan: Schemas['PublicPlanDto']) {
  return plan.sell && plan.capacity_limit !== 'Sold out' && plan.capacity_limit !== 0 &&
    (plan.capacity_remaining == null || plan.capacity_remaining > 0);
}

function formatPlanQuota(transferEnable: number): string {
  // Round-5 U5: PublicPlanDto.transfer_enable is a GB integer
  // (guest.rs display_gb), NOT bytes. Dashboard sub.transfer_enable
  // is bytes — do not unify. 0 means unlimited.
  if (transferEnable <= 0) return '∞';
  return `${transferEnable} GB`;
}

export function PlansPage() {
  const { t } = useI18n();
  const toast = useToast();
  const navigate = useNavigate();
  const queryClient = useQueryClient();

  const [planId, setPlanId] = useState<number | null>(null);
  const [selectedPeriod, setSelectedPeriod] = useState<PlanPeriodKey>('month_price');
  const [couponInput, setCouponInput] = useState('');
  const [appliedCoupon, setAppliedCoupon] = useState<Schemas['CouponDto'] | null>(null);
  const planButton = useRef<HTMLButtonElement | null>(null);

  const plansQuery = useQuery({
    queryKey: ['user', 'plans'],
    queryFn: async () => {
      const data = unwrapEnvelope(await apiClient.GET('/api/v1/user/plan/fetch'));
      return Array.isArray(data) ? data : [data];
    },
  });

  const commConfigQuery = useCommConfig();

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const plans = useMemo(
    () => (plansQuery.data ?? []).filter((p) => p.show),
    [plansQuery.data],
  );

  const tags = useMemo(() => {
    const set = new Set<string>();
    for (const plan of plans) {
      for (const tag of plan.tags) {
        if (tag.trim()) set.add(tag.trim());
      }
    }
    return Array.from(set);
  }, [plans]);
  const { selected: selectedTag, control: tagControl } = useListFilter(tags);

  const filteredPlans = useMemo(() => {
    if (selectedTag === null) return plans;
    return plans.filter((p) => p.tags.some((tag) => tag.trim() === selectedTag));
  }, [plans, selectedTag]);

  const openPlanCheckout = (plan: Schemas['PublicPlanDto']) => {
    const periods = getAvailablePeriods(plan);
    if (!periods.length || !available(plan)) return;
    setPlanId(plan.id);
    setSelectedPeriod(periods[0]?.key ?? 'month_price');
    setCouponInput('');
    setAppliedCoupon(null);
  };

  const checkoutPlan = plans.find(plan => plan.id === planId);
  const modalPeriods = checkoutPlan ? getAvailablePeriods(checkoutPlan) : [];
  const activePeriod = modalPeriods.find(p => p.key === selectedPeriod) ?? modalPeriods[0];
  const basePriceCents = activePeriod?.priceCents ?? 0;
  const canOrder = !!checkoutPlan && available(checkoutPlan) && !!activePeriod;
  const selection = useMemo(() => canOrder && checkoutPlan && activePeriod
    ? { code: couponInput.trim(), period: activePeriod.key, planId: checkoutPlan.id }
    : null, [canOrder, couponInput, activePeriod?.key, checkoutPlan?.id]);
  const currentSelection = useRef(selection);
  useLayoutEffect(() => {
    currentSelection.current = selection;
    if (!checkoutPlan) setPlanId(null);
    if (activePeriod && activePeriod.key !== selectedPeriod) setSelectedPeriod(activePeriod.key);
    if (appliedCoupon?.limit_period?.length &&
        (!activePeriod || !appliedCoupon.limit_period.includes(activePeriod.key))) {
      setAppliedCoupon(null);
    }
  }, [selection, checkoutPlan, activePeriod?.key, selectedPeriod, appliedCoupon]);

  const couponMutation = useMutation({
    mutationFn: async (vars: { code: string; period: PlanPeriodKey; planId: number }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/coupon/check', {
          body: { code: vars.code, plan_id: vars.planId, period: vars.period },
        }),
      ),
    onSuccess: (coupon, vars) => {
      if (currentSelection.current !== vars) return;
      if (coupon.code !== vars.code) {
        setAppliedCoupon(null);
        toast.error(t('Invalid coupon'));
        return;
      }
      setAppliedCoupon(coupon);
      toast.success(t('plan.couponApplied', { name: coupon.name }));
    },
    onError: (err, vars) => {
      if (currentSelection.current !== vars) return;
      setAppliedCoupon(null);
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Invalid coupon'));
    },
  });

  const createOrderMutation = useMutation({
    mutationFn: async () => {
      if (!selection) {
        throw new ApiRequestError('This subscription does not exist');
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v1/user/order/save', {
          body: {
            plan_id: selection.planId,
            period: selection.period,
            coupon_code: appliedCoupon?.code ?? null,
          },
        }),
      );
    },
    onSuccess: (tradeNo) => {
      void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
      setPlanId(null);
      void navigate({ to: '/orders/$tradeNo', params: { tradeNo } });
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const discountCents = useMemo(() => {
    if (!appliedCoupon || basePriceCents <= 0) return 0;
    if (appliedCoupon.type === 1) {
      return Math.min(basePriceCents, Math.max(0, appliedCoupon.value));
    }
    if (appliedCoupon.type === 2) {
      const pct = Math.min(100, Math.max(0, appliedCoupon.value));
      return Math.min(basePriceCents, Math.round((basePriceCents * pct) / 100));
    }
    return 0;
  }, [appliedCoupon, basePriceCents]);

  const estimatedTotalCents = Math.max(0, basePriceCents - discountCents);

  return (
    <div className="space-y-4 sm:space-y-5">
      <header className="min-w-0 border-b border-border pb-4 sm:pb-5">
        <h1 className="text-[clamp(1.5rem,3vw,2rem)] leading-tight [overflow-wrap:anywhere]">{t('plan.title')}</h1>
        <p className="mt-1.5 max-w-2xl text-sm leading-relaxed text-secondary">{t('plan.subtitle')}</p>
      </header>

      {tagControl && <div className="min-w-0"><SegmentedControl {...tagControl} /></div>}

      {plansQuery.isError && !plansQuery.data ? (
        <QueryError onRetry={() => void plansQuery.refetch()} />
      ) : plansQuery.isLoading ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : filteredPlans.length === 0 ? (
        <div className="xb-surface rounded-2xl p-10 text-center text-sm text-secondary">
          {t('common.empty')}
        </div>
      ) : (
        <div className="xb-catalog-grid">
          {filteredPlans.map((plan) => {
            const periods = getAvailablePeriods(plan);
            const headlinePeriod = periods[0];
            const isSoldOut = !available(plan) || !headlinePeriod;
            const labels = plan.tags.map((tag) => tag.trim()).filter(Boolean);

            return (
              <article
                key={plan.id}
                className="xb-plan-card"
              >
                <div className="xb-plan-card-head">
                  <div className="flex min-w-0 items-start justify-between gap-2">
                    <h2 className="text-xl font-bold text-foreground [overflow-wrap:anywhere]">{plan.name}</h2>
                    <span className="grid size-8 shrink-0 place-items-center rounded-lg bg-subtle text-secondary">
                      <Package className="size-4" aria-hidden="true" />
                    </span>
                  </div>
                  {labels.length > 0 && (
                    <p className="mt-1 text-xs font-medium text-secondary [overflow-wrap:anywhere]">{labels.join(' · ')}</p>
                  )}
                  {headlinePeriod && (
                    <div className="mt-4 flex flex-wrap items-baseline gap-x-2 gap-y-0.5 tabular-nums">
                      <bdi className="xb-commerce-amount">{formatCents(headlinePeriod.priceCents, currencySymbol)}</bdi>
                      <span className="text-sm text-secondary">/ {t(`plan.period.${headlinePeriod.key}`)}</span>
                    </div>
                  )}
                </div>

                <dl className="xb-plan-specs">
                  <div>
                    <dt><Layers3 aria-hidden="true" />{t('plan.trafficQuota')}</dt>
                    <dd><bdi dir="ltr">{formatPlanQuota(plan.transfer_enable)}</bdi></dd>
                  </div>
                  <div>
                    <dt><Gauge aria-hidden="true" />{t('dash.speedLimit')}</dt>
                    <dd>{plan.speed_limit && plan.speed_limit > 0
                      ? <bdi dir="ltr">{plan.speed_limit} Mbps</bdi>
                      : t('dash.unlimitedSpeed')}</dd>
                  </div>
                </dl>
                {plan.content && <div className="xb-markdown xb-plan-description"><Markdown>{plan.content}</Markdown></div>}

                <div className="xb-plan-card-action">
                  <Button
                    type="button"
                    className="xb-commerce-button w-full justify-between"
                    variant="outline"
                    disabled={isSoldOut || createOrderMutation.isPending}
                    aria-haspopup="dialog"
                    onClick={(event) => {
                      planButton.current = event.currentTarget;
                      openPlanCheckout(plan);
                    }}
                  >
                    <span>{isSoldOut ? t('plan.soldOut') : t('plan.selectPlan')}</span>
                    {!isSoldOut && <ArrowRight className="size-4 shrink-0 rtl:rotate-180" aria-hidden="true" />}
                  </Button>
                </div>
              </article>
            );
          })}
        </div>
      )}

      {/* Billing Cycle & Coupon Trial Modal */}
      <Dialog
        open={!!checkoutPlan}
        onOpenChange={(open) => {
          if (!open && !createOrderMutation.isPending) setPlanId(null);
        }}
      >
        <DialogContent
          className="xb-plan-quote max-w-3xl p-0 sm:p-0"
          onCloseAutoFocus={(event) => {
            if (planButton.current?.isConnected && !planButton.current.disabled) {
              event.preventDefault();
              planButton.current.focus();
            }
            planButton.current = null;
          }}
        >
          {checkoutPlan && (
            <>
              <DialogHeader className="xb-quote-heading">
                <DialogTitle>{t('plan.checkoutTitle')}</DialogTitle>
                <DialogDescription>{checkoutPlan.name}</DialogDescription>
              </DialogHeader>

              <div className="xb-quote-grid">
                <div className="xb-quote-options space-y-4">
                <fieldset className="min-w-0 space-y-2.5">
                  <legend className="text-sm font-semibold">{t('plan.choosePeriod')}</legend>
                  <div className="grid gap-2">
                    {modalPeriods.map((period) => {
                      const active = period.key === activePeriod?.key;
                      return (
                        <button
                          key={period.key}
                          type="button"
                          disabled={createOrderMutation.isPending}
                          aria-pressed={active}
                          onClick={() => setSelectedPeriod(period.key)}
                          className={cn(
                            'xb-commerce-choice',
                            active
                              ? 'border-brand bg-brand-soft text-brand font-semibold'
                              : 'border-border bg-surface text-foreground hover:bg-subtle/60',
                          )}
                        >
                          <span className="flex min-w-0 flex-1 items-center gap-2">
                            <span className="xb-choice-indicator" aria-hidden="true">{active && <Check size={12} />}</span>
                            <span className="[overflow-wrap:anywhere]">{t(`plan.period.${period.key}`)}</span>
                          </span>
                          <bdi className="font-semibold">
                            {formatCents(period.priceCents, currencySymbol)}
                          </bdi>
                        </button>
                      );
                    })}
                  </div>
                </fieldset>

                <div className="space-y-2">
                  <Label htmlFor="coupon-input">{t('plan.couponLabel')}</Label>
                  <div className="flex flex-wrap items-center gap-2">
                    <Input
                      id="coupon-input"
                      className="min-w-28 flex-1"
                      disabled={createOrderMutation.isPending}
                      value={couponInput}
                      onChange={(e) => {
                        setCouponInput(e.target.value);
                        if (appliedCoupon && e.target.value.trim() !== appliedCoupon.code) {
                          setAppliedCoupon(null);
                        }
                      }}
                      placeholder={t('plan.couponPlaceholder')}
                    />
                    <Button
                      type="button"
                      variant="outline"
                      className="xb-commerce-button"
                      disabled={!selection?.code || couponMutation.isPending || createOrderMutation.isPending}
                      onClick={() => selection && couponMutation.mutate(selection)}
                    >
                      <Tag className="h-4 w-4" aria-hidden="true" />
                      <span>{t('plan.verifyCoupon')}</span>
                    </Button>
                  </div>
                  {appliedCoupon && (
                    <p className="inline-flex items-center gap-1.5 text-xs font-medium text-success">
                      <Check className="h-3.5 w-3.5" />
                      <span>{t('plan.couponApplied', { name: appliedCoupon.name })}</span>
                    </p>
                  )}
                </div>
                </div>

                <div className="xb-quote-summary">
                  <dl className="space-y-2.5 text-sm tabular-nums">
                    <div className="xb-receipt-line text-secondary">
                      <dt>{t('plan.subtotal')}</dt>
                      <dd><bdi>{formatCents(basePriceCents, currencySymbol)}</bdi></dd>
                    </div>
                    {discountCents > 0 && (
                      <div className="xb-receipt-line text-success">
                        <dt>{t('plan.discount')}</dt>
                        <dd><bdi>-{formatCents(discountCents, currencySymbol)}</bdi></dd>
                      </div>
                    )}
                    <div className="space-y-1 border-t border-border pt-3" aria-live="polite" aria-atomic="true">
                      <dt className="text-sm font-semibold text-secondary">{t('plan.estimatedTotal')}</dt>
                      <dd><bdi className="xb-commerce-amount">{formatCents(estimatedTotalCents, currencySymbol)}</bdi></dd>
                    </div>
                  </dl>
                  <Button
                    type="button"
                    className="xb-commerce-button mt-4 w-full"
                    disabled={!canOrder || createOrderMutation.isPending || couponMutation.isPending}
                    onClick={() => createOrderMutation.mutate()}
                  >
                    {t('plan.createOrderBtn')}
                    <ArrowRight className="size-4 shrink-0 rtl:rotate-180" aria-hidden="true" />
                  </Button>
                </div>
              </div>
            </>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
