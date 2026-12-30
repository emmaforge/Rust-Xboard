import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useNavigate } from '@tanstack/react-router';
import { Check, Tag } from 'lucide-react';
import { useMemo, useRef, useState } from 'react';
import { Markdown } from '@/components/Markdown';
import { ApiRequestError, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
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

  const [selectedTag, setSelectedTag] = useState<string>('__ALL__');
  const [checkoutPlan, setCheckoutPlan] = useState<Schemas['PublicPlanDto'] | null>(null);
  const [selectedPeriod, setSelectedPeriod] = useState<PlanPeriodKey>('month_price');
  const [couponInput, setCouponInput] = useState('');
  const [appliedCoupon, setAppliedCoupon] = useState<Schemas['CouponDto'] | null>(null);

  const plansQuery = useQuery({
    queryKey: ['user', 'plans'],
    queryFn: async () => {
      const data = unwrapEnvelope(await apiClient.GET('/api/v1/user/plan/fetch'));
      return Array.isArray(data) ? data : [data];
    },
  });

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const plans = useMemo(
    () => (plansQuery.data ?? []).filter((p) => p.show),
    [plansQuery.data],
  );

  const tagOptions = useMemo(() => {
    const set = new Set<string>();
    for (const plan of plans) {
      for (const tag of plan.tags) {
        if (tag.trim()) set.add(tag.trim());
      }
    }
    const tags = Array.from(set);
    if (tags.length === 0) return [];
    return [
      { value: '__ALL__', label: t('common.all') },
      ...tags.map((tag) => ({ value: tag, label: tag })),
    ];
  }, [plans, t]);

  const filteredPlans = useMemo(() => {
    if (selectedTag === '__ALL__') return plans;
    return plans.filter((p) => p.tags.some((tag) => tag.trim() === selectedTag));
  }, [plans, selectedTag]);

  const openPlanCheckout = (plan: Schemas['PublicPlanDto']) => {
    const periods = getAvailablePeriods(plan);
    if (periods.length === 0) return;
    setCheckoutPlan(plan);
    setSelectedPeriod(periods[0]?.key ?? 'month_price');
    setCouponInput('');
    setAppliedCoupon(null);
  };

  // Round-5 U5: coupon check carries its initiating selection;
  // a result landing after the user changed code/period/plan is
  // dropped instead of attaching the old coupon to the new choice.
  const couponSelectionRef = useRef({ code: '', period: selectedPeriod, planId: 0 });
  couponSelectionRef.current = {
    code: couponInput.trim(),
    period: selectedPeriod,
    planId: checkoutPlan?.id ?? 0,
  };
  const couponMutation = useMutation({
    mutationFn: async (vars: { code: string; period: PlanPeriodKey; planId: number }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/coupon/check', {
          body: { code: vars.code, plan_id: vars.planId, period: vars.period },
        }),
      ),
    onSuccess: (coupon, vars) => {
      const cur = couponSelectionRef.current;
      if (cur.code !== vars.code || cur.period !== vars.period || cur.planId !== vars.planId) {
        return;
      }
      setAppliedCoupon(coupon);
      toast.success(t('plan.couponApplied', { name: coupon.name }));
    },
    onError: (err, vars) => {
      const cur = couponSelectionRef.current;
      if (cur.code !== vars.code || cur.period !== vars.period || cur.planId !== vars.planId) {
        return;
      }
      setAppliedCoupon(null);
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Invalid coupon'));
    },
  });

  const createOrderMutation = useMutation({
    mutationFn: async () => {
      if (!checkoutPlan) {
        throw new ApiRequestError('This subscription does not exist');
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v1/user/order/save', {
          body: {
            plan_id: checkoutPlan.id,
            // Round-5 U5: send the period the estimate actually
            // shows (activePeriodObj), not a stale selectedPeriod
            // whose price was deleted under the open dialog.
            period: activePeriodObj?.key ?? selectedPeriod,
            coupon_code: appliedCoupon?.code ?? null,
          },
        }),
      );
    },
    onSuccess: (tradeNo) => {
      void queryClient.invalidateQueries({ queryKey: ['user', 'orders'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
      setCheckoutPlan(null);
      void navigate({ to: '/orders/$tradeNo', params: { tradeNo } });
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const freshCheckoutPlan = checkoutPlan
    ? (plans.find((p) => p.id === checkoutPlan.id) ?? checkoutPlan)
    : null;
  const modalPeriods = freshCheckoutPlan ? getAvailablePeriods(freshCheckoutPlan) : [];
  const activePeriodObj =
    modalPeriods.find((p) => p.key === selectedPeriod) ?? modalPeriods[0] ?? null;
  const basePriceCents = activePeriodObj?.priceCents ?? 0;
  couponSelectionRef.current = {
    code: couponInput.trim(),
    period: activePeriodObj?.key ?? selectedPeriod,
    planId: checkoutPlan?.id ?? 0,
  };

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
    <div className="space-y-7">
      <div className="flex flex-col gap-4 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('plan.title')}</h1>
          <p className="mt-1 text-sm text-secondary">{t('plan.subtitle')}</p>
        </div>

        {tagOptions.length > 0 && (
          <SegmentedControl
            options={tagOptions}
            value={selectedTag}
            onChange={setSelectedTag}
          />
        )}
      </div>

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
        <div className="grid grid-cols-1 gap-6 md:grid-cols-2 lg:grid-cols-3">
          {filteredPlans.map((plan) => {
            const periods = getAvailablePeriods(plan);
            const headlinePeriod = periods[0];
            const isSoldOut =
              !plan.sell ||
              plan.capacity_limit === 'Sold out' ||
              plan.capacity_limit === 0 ||
              (plan.capacity_remaining !== null &&
                plan.capacity_remaining !== undefined &&
                plan.capacity_remaining <= 0) ||
              periods.length === 0;

            return (
              <div
                key={plan.id}
                className="xb-surface-interactive flex flex-col justify-between rounded-2xl p-6 sm:p-7"
              >
                <div>
                  <div>
                    <h2 className="text-xl font-bold text-foreground">{plan.name}</h2>
                    {plan.tags.length > 0 && (
                      <p className="mt-1 text-xs font-medium text-brand">
                        {plan.tags.map((tag) => tag.trim()).filter(Boolean).join(' · ')}
                      </p>
                    )}
                  </div>

                  {headlinePeriod && (
                    <div className="mt-5 flex items-baseline gap-1.5 tabular-nums">
                      <span className="font-display text-3xl sm:text-4xl font-bold tracking-tight text-foreground">
                        {formatCents(headlinePeriod.priceCents, currencySymbol)}
                      </span>
                      <span className="text-sm text-secondary">
                        / {t(`plan.period.${headlinePeriod.key}`)}
                      </span>
                    </div>
                  )}

                  <div className="mt-5 grid grid-cols-2 gap-4 border-y border-border/80 py-3.5 text-xs">
                    <div>
                      <span className="text-secondary">{t('plan.trafficQuota')}</span>
                      <p className="mt-0.5 text-sm font-semibold text-foreground tabular-nums">
                        <span dir="ltr" className="inline-block">
                          {formatPlanQuota(plan.transfer_enable)}
                        </span>
                      </p>
                    </div>
                    <div>
                      <span className="text-secondary">{t('dash.speedLimit')}</span>
                      <p className="mt-0.5 text-sm font-semibold text-foreground tabular-nums">
                        {plan.speed_limit && plan.speed_limit > 0 ? (
                          <span dir="ltr" className="inline-block">
                            {`${plan.speed_limit} Mbps`}
                          </span>
                        ) : (
                          t('dash.unlimitedSpeed')
                        )}
                      </p>
                    </div>
                  </div>

                  {plan.content && (
                    <div className="xb-markdown mt-5 text-sm">
                      <Markdown>{plan.content}</Markdown>
                    </div>
                  )}
                </div>

                <div className="mt-7 pt-1">
                  <Button
                    type="button"
                    className="w-full"
                    variant={isSoldOut ? 'secondary' : 'default'}
                    disabled={isSoldOut || createOrderMutation.isPending}
                    onClick={() => openPlanCheckout(plan)}
                  >
                    {isSoldOut ? t('plan.soldOut') : t('plan.selectPlan')}
                  </Button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {/* Billing Cycle & Coupon Trial Modal */}
      <Dialog
        open={checkoutPlan !== null}
        onOpenChange={(open) => {
          if (!open && !createOrderMutation.isPending) setCheckoutPlan(null);
        }}
      >
        <DialogContent className="max-w-lg">
          {checkoutPlan && (
            <>
              <DialogHeader>
                <DialogTitle>{t('plan.checkoutTitle')}</DialogTitle>
                <DialogDescription>{checkoutPlan.name}</DialogDescription>
              </DialogHeader>

              <div className="space-y-5">
                <div className="space-y-2.5">
                  <Label>{t('plan.choosePeriod')}</Label>
                  <div className="grid grid-cols-2 gap-2.5">
                    {modalPeriods.map((period) => {
                      const active = period.key === selectedPeriod;
                      return (
                        <button
                          key={period.key}
                          type="button"
                          disabled={createOrderMutation.isPending}
                          onClick={() => {
                            setSelectedPeriod(period.key);
                            if (
                              appliedCoupon?.limit_period &&
                              appliedCoupon.limit_period.length > 0 &&
                              !appliedCoupon.limit_period.includes(period.key)
                            ) {
                              setAppliedCoupon(null);
                            }
                          }}
                          className={cn(
                            'flex items-center justify-between rounded-xl border px-3.5 py-3 text-start text-sm transition-[border-color,background-color,color] duration-180 cursor-pointer tabular-nums',
                            active
                              ? 'border-brand bg-brand-soft text-brand font-semibold'
                              : 'border-border bg-surface text-foreground hover:bg-subtle/60',
                          )}
                        >
                          <span>{t(`plan.period.${period.key}`)}</span>
                          <span className="font-semibold">
                            {formatCents(period.priceCents, currencySymbol)}
                          </span>
                        </button>
                      );
                    })}
                  </div>
                </div>

                <div className="space-y-2">
                  <Label htmlFor="coupon-input">{t('plan.couponLabel')}</Label>
                  <div className="flex items-center gap-2">
                    <Input
                      id="coupon-input"
                      // Round-18 C18-P2-1: freeze coupon editing
                      // while the order is being created -- the
                      // payload already snapshotted the coupon,
                      // so a late verify would show a discount
                      // the created order does not have.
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
                      disabled={!couponInput.trim() || couponMutation.isPending || createOrderMutation.isPending}
                      onClick={() =>
                        checkoutPlan &&
                        couponMutation.mutate({
                          code: couponInput.trim(),
                          period: activePeriodObj?.key ?? selectedPeriod,
                          planId: checkoutPlan.id,
                        })
                      }
                    >
                      <Tag className="h-4 w-4" />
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

                <div className="space-y-2 rounded-xl bg-subtle/65 p-4 text-sm tabular-nums">
                  <div className="flex items-center justify-between text-secondary">
                    <span>{t('plan.subtotal')}</span>
                    <span>{formatCents(basePriceCents, currencySymbol)}</span>
                  </div>
                  {discountCents > 0 && (
                    <div className="flex items-center justify-between text-success">
                      <span>{t('plan.discount')}</span>
                      <span>-{formatCents(discountCents, currencySymbol)}</span>
                    </div>
                  )}
                  <div className="flex items-center justify-between border-t border-border/80 pt-2.5 text-base font-bold text-foreground">
                    <span>{t('plan.estimatedTotal')}</span>
                    <span>{formatCents(estimatedTotalCents, currencySymbol)}</span>
                  </div>
                </div>

                <Button
                  type="button"
                  className="w-full"
                  disabled={
                    createOrderMutation.isPending ||
                    couponMutation.isPending ||
                    !activePeriodObj ||
                    (freshCheckoutPlan !== null &&
                      (!freshCheckoutPlan.sell ||
                        (freshCheckoutPlan.capacity_remaining !== null &&
                          freshCheckoutPlan.capacity_remaining !== undefined &&
                          freshCheckoutPlan.capacity_remaining <= 0)))
                  }
                  onClick={() => createOrderMutation.mutate()}
                >
                  {t('plan.createOrderBtn')}
                </Button>
              </div>
            </>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
