import {
  closestCenter,
  DndContext,
  type DragEndEvent,
  PointerSensor,
  useSensor,
  useSensors,
} from '@dnd-kit/core';
import {
  arrayMove,
  SortableContext,
  useSortable,
  rectSortingStrategy,
} from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Edit3, GripVertical, Plus, Trash2 } from 'lucide-react';
import { useEffect, useState } from 'react';
import { useForm } from 'react-hook-form';
import { z } from 'zod';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { Switch } from '@/components/ui/controls';
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import {
  centsToYuanString,
  formatCents,
  PLAN_PERIOD_KEYS,
  parseStrictNonNegativeInt,
  parseYuanToCents,
  planPeriodLabel,
} from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

const GIB_BYTES = 1073741824n;

function bytesToGibExactString(bytes: number): string {
  if (!Number.isFinite(bytes)) return '0';
  const neg = bytes < 0;
  let rest = BigInt(Math.trunc(Math.abs(bytes)));
  const whole = rest / GIB_BYTES;
  rest %= GIB_BYTES;
  if (rest === 0n) return `${neg ? '-' : ''}${whole}`;
  let frac = '';
  while (rest !== 0n && frac.length < 30) {
    rest *= 10n;
    frac += String(rest / GIB_BYTES);
    rest %= GIB_BYTES;
  }
  return `${neg ? '-' : ''}${whole}.${frac.replace(/0+$/, '')}`;
}

function gibStringToBytesExact(raw: string): bigint | null {
  const m = /^(\d+)(?:\.(\d+))?$/.exec(raw.trim());
  if (!m) return null;
  const frac = m[2] ?? '';
  if (frac.length > 30) return null;
  const scaled = BigInt(m[1] + frac) * GIB_BYTES;
  const denom = 10n ** BigInt(frac.length);
  if (scaled % denom !== 0n) return null;
  const bytes = scaled / denom;
  return bytes > 0n && bytes <= 9007199254740991n ? bytes : null;
}

const planFormSchema = z.object({
  name: z.string().trim().min(1, t('plans.k001')),
  groupId: z.string(),
  // Round-25 (`round25_plan_exact_transfer`): exact
  // decimal GiB string (1.5 GiB stored quota displays
  // and round-trips exactly; the old integer field
  // truncated it to 1 on rename).
  transferEnableGb: z
    .string()
    .trim()
    .regex(/^\d+(\.\d+)?$/, t('plans.k002'))
    .refine((v) => gibStringToBytesExact(v) !== null, t('plans.k002')),
  speedLimit: z.string(),
  deviceLimit: z.string(),
  capacityLimit: z.string(),
  resetTrafficMethod: z.string(),
  tagsText: z.string(),
  content: z.string(),
  forceUpdate: z.boolean(),
  month_price: z.string(),
  quarter_price: z.string(),
  half_year_price: z.string(),
  year_price: z.string(),
  two_year_price: z.string(),
  three_year_price: z.string(),
  onetime_price: z.string(),
  reset_price: z.string(),
});

type PlanFormValues = z.infer<typeof planFormSchema>;

function SortablePlanCard({
  plan,
  quickPending,
  onQuickUpdate,
  onEdit,
  onDelete,
}: {
  plan: Schemas['AdminPlanDto'];
  quickPending: boolean;
  onQuickUpdate: (id: number, patch: { show?: boolean; sell?: boolean; renew?: boolean }) => void;
  onEdit: (plan: Schemas['AdminPlanDto']) => void;
  onDelete: (id: number) => void;
}) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id: plan.id,
  });
  const priceEntries = Object.entries(plan.prices);
  const occupancy =
    plan.users_count > 0 ? Math.min(100, Math.round((plan.active_users_count / plan.users_count) * 100)) : 0;
  const toggles: Array<{
    label: string;
    checked: boolean;
    onChange: (v: boolean) => void;
  }> = [
    { label: t('plans.k015'), checked: plan.show, onChange: (v) => onQuickUpdate(plan.id, { show: v }) },
    { label: t('plans.k016'), checked: plan.sell, onChange: (v) => onQuickUpdate(plan.id, { sell: v }) },
    { label: t('plans.k017'), checked: plan.renew, onChange: (v) => onQuickUpdate(plan.id, { renew: v }) },
  ];

  return (
    <article
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`flex flex-col overflow-hidden rounded-[1.75rem] border bg-surface ${
        plan.sell ? 'border-brand/50' : 'border-border'
      } ${isDragging ? 'opacity-70' : ''}`}
    >
      <div className={`h-1.5 ${plan.sell ? 'bg-brand' : 'bg-subtle'}`} aria-hidden="true" />
      <div className="flex flex-1 flex-col p-6">
        <div className="flex items-start justify-between gap-3">
          <div className="min-w-0">
            <p className="text-sm font-semibold text-secondary tabular-nums">
              #{plan.id} · {plan.group?.name ?? t('plans.k003')}
            </p>
            <h2 className="mt-1.5 truncate text-2xl leading-tight font-[750] tracking-[-0.02em] text-foreground">
              {plan.name}
            </h2>
          </div>
          <button
            type="button"
            aria-label={plan.name}
            className="flex h-11 w-11 shrink-0 cursor-grab items-center justify-center rounded-xl text-secondary hover:bg-subtle hover:text-foreground active:cursor-grabbing"
            {...attributes}
            {...listeners}
          >
            <GripVertical className="h-5 w-5" />
          </button>
        </div>

        <div className="mt-6 flex items-baseline gap-2">
          <span className="font-display text-[2.75rem] leading-none font-[750] tracking-[-0.03em] text-foreground tabular-nums">
              {bytesToGibExactString(plan.transfer_enable_bytes ?? plan.transfer_enable * 1073741824)}
          </span>
          <span className="text-base font-semibold text-secondary">GB · {t('plans.k012')}</span>
        </div>
        {plan.transfer_enable_raw > 0 && plan.transfer_enable_raw < 1048576 && (
          <p className="mt-2 text-[11px] text-amber-600 dark:text-amber-400">
            {t('plans.k054', { v0: String(plan.transfer_enable_raw) })}
          </p>
        )}

        {plan.tags.length > 0 ? (
          <div className="mt-4 flex flex-wrap gap-1.5">
            {plan.tags.map((tag) => (
              <span
                key={tag}
                className="rounded-full border border-border bg-subtle/60 px-2.5 py-1 text-[13px] font-semibold text-foreground"
              >
                {tag}
              </span>
            ))}
          </div>
        ) : null}

        <dl className="mt-6 divide-y divide-border border-y border-border">
          {priceEntries.length === 0 ? (
            <div className="flex items-center justify-between py-3 text-[15px]">
              <dt className="font-medium text-secondary">{t('plans.k013')}</dt>
              <dd className="font-semibold text-foreground">—</dd>
            </div>
          ) : (
            priceEntries.map(([period, cents]) => (
              <div key={period} className="flex items-center justify-between gap-4 py-3 text-[15px]">
                <dt className="font-medium text-secondary">{planPeriodLabel(period)}</dt>
                <dd className="font-[700] text-foreground tabular-nums">{formatCents(cents)}</dd>
              </div>
            ))
          )}
        </dl>

        <div className="mt-5">
          <div className="flex items-baseline justify-between gap-3 text-sm">
            <span className="font-semibold text-secondary">{t('plans.k014')}</span>
            <span className="text-foreground tabular-nums">
              <strong className="text-lg font-[750]">{plan.active_users_count}</strong>
              <span className="font-medium text-secondary"> / {plan.users_count}</span>
            </span>
          </div>
          <div className="mt-2 h-2 overflow-hidden rounded-full bg-subtle" aria-hidden="true">
            <div className="h-full rounded-full bg-brand" style={{ width: `${occupancy}%` }} />
          </div>
        </div>

        <div className="mt-5 mb-5 divide-y divide-border border-t border-border">
          {toggles.map((toggle) => (
            <label
              key={toggle.label}
              className="flex min-h-11 cursor-pointer items-center justify-between gap-4 py-1.5 text-[15px] font-semibold text-foreground"
            >
              <span>{toggle.label}</span>
              <Switch checked={toggle.checked} disabled={quickPending} onCheckedChange={toggle.onChange} />
            </label>
          ))}
        </div>

        <div className="mt-auto flex items-center justify-end gap-2 border-t border-border pt-4 [margin-top:auto]">
          {/* footer pinned to card bottom */}
          <Button type="button" variant="outline" className="h-11 px-4" onClick={() => onEdit(plan)}>
            <Edit3 className="h-4 w-4" />
            <span>{t('common.actions')}</span>
          </Button>
          <Button aria-label={t('common.delete')} title={t('common.delete')}
            type="button"
            variant="ghost"
            size="icon"
            className="h-11 w-11"
            onClick={() => onDelete(plan.id)}
          >
            <Trash2 className="h-4.5 w-4.5 text-danger" />
          </Button>
        </div>
      </div>
    </article>
  );
}

export function PlansPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [plans, setPlans] = useState<Schemas['AdminPlanDto'][]>([]);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['AdminPlanDto'] | null>(null);
  const [deletedUnknownPrices, setDeletedUnknownPrices] = useState<Set<string>>(
    new Set(),
  );

  const sensors = useSensors(useSensor(PointerSensor, { activationConstraint: { distance: 5 } }));

  const form = useForm<PlanFormValues>({
    resolver: zodResolver(planFormSchema),
    defaultValues: {
      name: '',
      groupId: '',
      transferEnableGb: '100',
      speedLimit: '',
      deviceLimit: '',
      capacityLimit: '',
      resetTrafficMethod: '',
      tagsText: '',
      content: '',
      forceUpdate: false,
      month_price: '',
      quarter_price: '',
      half_year_price: '',
      year_price: '',
      two_year_price: '',
      three_year_price: '',
      onetime_price: '',
      reset_price: '',
    },
  });

  const plansQuery = useQuery({
    queryKey: ['admin', 'plans'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plan/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const groupsQuery = useQuery({
    queryKey: ['admin', 'server-groups'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/group/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  useEffect(() => {
    if (plansQuery.data) setPlans(plansQuery.data);
  }, [plansQuery.data]);

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'plans'] });
  };

  const sortMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plan/sort', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (affected) => {
      invalidate();
      if (affected === 0) {
        toast.error(t('plans.k047'));
        return;
      }
      toast.success(t('plans.k004', { count: affected }));
    },
    onError: () => invalidate(),
  });

  const quickUpdateMutation = useMutation({
    mutationFn: async ({
      id,
      patch,
    }: {
      id: number;
      patch: { show?: boolean; sell?: boolean; renew?: boolean };
    }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plan/update', {
          params: { path: adminPathParams() },
          body: { id, ...patch },
        }),
      ),
    onSuccess: invalidate,
  });

  const saveMutation = useMutation({
    mutationFn: async (values: PlanFormValues) => {
      // Round-24 C24-P2-1 form3/4 (`round24_dto_untouched_carryback`):
      // unknown price period keys and alias double-keys
      // survive a rename; only edited period fields rewrite.
      const prices: Record<string, unknown> = {};
      // Round-25 form2: unchanged stored prices (unknown
      // period keys, negative cents) carry verbatim in
      // cents; the backend verifies they match the stored
      // plan exactly. Unknown keys are deletable in the
      // drawer instead of deadlocking the rename.
      const pricesVerbatim: Record<string, number> = {};
      const knownPriceKeys = new Set<string>([
        ...PLAN_PERIOD_KEYS,
        'monthly', 'quarterly', 'half_yearly', 'yearly',
        'two_yearly', 'three_yearly', 'onetime', 'reset_traffic',
      ]);
      const legacyOf: Record<string, string> = {
        month_price: 'monthly', quarter_price: 'quarterly',
        half_year_price: 'half_yearly', year_price: 'yearly',
        two_year_price: 'two_yearly',
        three_year_price: 'three_yearly',
        onetime_price: 'onetime', reset_price: 'reset_traffic',
      };
      if (editing) {
        for (const [k, v] of Object.entries(editing.prices)) {
          if (!knownPriceKeys.has(k) && !deletedUnknownPrices.has(k)) {
            pricesVerbatim[k] = v;
          }
        }
      }
      for (const periodKey of PLAN_PERIOD_KEYS) {
        const raw = values[periodKey].trim();
        if (editing) {
          const canonical = legacyOf[periodKey];
          const storedKey =
            canonical in editing.prices
              ? canonical
              : periodKey in editing.prices
                ? periodKey
                : null;
          const initialDisplay =
            storedKey === null
              ? ''
              : centsToYuanString(editing.prices[storedKey]);
          if (raw === initialDisplay) {
            if (storedKey !== null) {
              pricesVerbatim[storedKey] = editing.prices[storedKey];
            }
            continue;
          }
        }
        if (!raw) {
          prices[periodKey] = null;
          continue;
        }
        const validatedCents = parseYuanToCents(raw);
        if (validatedCents === null || validatedCents < 0) {
          throw new ApiRequestError(t('plans.k045', { v0: planPeriodLabel(periodKey) }));
        }
        // Backend `plan/save` normalizes yuan decimal strings into exact integer cents.
        prices[periodKey] = raw;
      }

      // Round-10 C10-P1-2: strict limit parse -- "abc" used to
      // become NaN -> JSON null = unlimited (silent widening),
      // "-5" saved negative, "1.9"/"10abc" truncated.
      // Round-26 C26-P2-1 form2 (`round26_plan_small_bytes`):
      // stored quota in (0, 1MiB) is ambiguous legacy-GiB vs
      // exact bytes; the DTO reads it as GiB. Saving with the
      // quota field untouched would silently explode a
      // small-bytes plan, so require re-entering the quota.
      if (
        editing &&
        editing.transfer_enable_raw > 0 &&
        editing.transfer_enable_raw < 1048576 &&
        values.transferEnableGb ===
          bytesToGibExactString(editing.transfer_enable_bytes)
      ) {
        throw new ApiRequestError(
          t('plans.k054', { v0: String(editing.transfer_enable_raw) }),
        );
      }
      // Round-27 C27-P2-2 (`round27_plan_small_bytes_block`):
      // chosen side = block (frontend + backend). A NEW or
      // changed exact quota in (0, 1MiB) would be read by
      // the user-side DTO as a legacy GiB count (~10^9x
      // amplification). Carrying the exact stored raw value
      // unchanged is the only exception.
      const exactBytes = gibStringToBytesExact(values.transferEnableGb);
      if (
        exactBytes !== null &&
        exactBytes > 0n &&
        exactBytes < 1048576n &&
        !(editing && BigInt(editing.transfer_enable_raw) === exactBytes)
      ) {
        throw new ApiRequestError(
          t('plans.k055', { v0: exactBytes.toString() }),
        );
      }
      const speedLimit = parseStrictNonNegativeInt(values.speedLimit);
      const deviceLimit = parseStrictNonNegativeInt(values.deviceLimit);
      const capacityLimit = parseStrictNonNegativeInt(values.capacityLimit);
      if (speedLimit === null || deviceLimit === null || capacityLimit === null) {
        throw new ApiRequestError(t('plans.k048'));
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plan/save', {
          params: { path: adminPathParams() },
          body: {
            id: editing?.id ?? null,
            name: values.name,
            group_id: values.groupId ? Number.parseInt(values.groupId, 10) : null,
            transfer_enable: Math.max(
              1,
              Math.floor(Number(values.transferEnableGb) || 1),
            ),
            transfer_enable_bytes: Number(
              gibStringToBytesExact(values.transferEnableGb) ?? 0n,
            ),
            prices_verbatim_cents: pricesVerbatim,
            speed_limit: speedLimit ?? null,
            device_limit: deviceLimit ?? null,
            capacity_limit: capacityLimit ?? null,
            reset_traffic_method: values.resetTrafficMethod
              ? Number.parseInt(values.resetTrafficMethod, 10)
              : null,
            tags:
              editing && values.tagsText === editing.tags.join(', ')
                ? editing.tags
                : [
                    ...values.tagsText
                      .split(',')
                      .map((t) => t.trim())
                      .filter(Boolean),
                    ...(editing?.tags.filter(
                      (tg) => tg !== tg.trim() || tg.includes(',') || tg === '',
                    ) ?? []),
                  ],
            content: values.content,
            prices,
            force_update: values.forceUpdate,
          },
        }),
      );
    },
    onSuccess: () => {
      setDrawerOpen(false);
      invalidate();
      toast.success(t('plans.k005'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('plans.k006'));
    },
  });

  const dropMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plan/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      invalidate();
      toast.success(t('plans.k007'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('plans.k008'));
    },
  });

  // Round-14 C14-P2-6: one mutex for sort/quick/save/drop.
  const planMutex = useActionMutex();
  const planPending = useMutexPendingList(planMutex, 'plans', [
    sortMutation.isPending,
    quickUpdateMutation.isPending,
    saveMutation.isPending,
    dropMutation.isPending,
  ]);

  const openDrawer = (plan: Schemas['AdminPlanDto'] | null) => {
    if (planPending) return;
    setEditing(plan);
    setDeletedUnknownPrices(new Set());
    form.reset({
      name: plan?.name ?? '',
      groupId: plan?.group_id ? String(plan.group_id) : '',
      transferEnableGb: plan
        ? bytesToGibExactString(
            plan.transfer_enable_bytes ?? plan.transfer_enable * 1073741824,
          )
        : '100',
      speedLimit: plan?.speed_limit != null ? String(plan.speed_limit) : '',
      deviceLimit: plan?.device_limit != null ? String(plan.device_limit) : '',
      capacityLimit: plan?.capacity_limit != null ? String(plan.capacity_limit) : '',
      resetTrafficMethod:
        plan?.reset_traffic_method !== null && plan?.reset_traffic_method !== undefined
          ? String(plan.reset_traffic_method)
          : '',
      tagsText: plan?.tags.join(', ') ?? '',
      content: plan?.content ?? '',
      forceUpdate: plan?.force_update ?? false,
      month_price: centsToYuanString(plan?.prices.monthly ?? plan?.prices.month_price),
      quarter_price: centsToYuanString(plan?.prices.quarterly ?? plan?.prices.quarter_price),
      half_year_price: centsToYuanString(plan?.prices.half_yearly ?? plan?.prices.half_year_price),
      year_price: centsToYuanString(plan?.prices.yearly ?? plan?.prices.year_price),
      two_year_price: centsToYuanString(plan?.prices.two_yearly ?? plan?.prices.two_year_price),
      three_year_price: centsToYuanString(plan?.prices.three_yearly ?? plan?.prices.three_year_price),
      onetime_price: centsToYuanString(plan?.prices.onetime ?? plan?.prices.onetime_price),
      reset_price: centsToYuanString(plan?.prices.reset_traffic ?? plan?.prices.reset_price),
    });
    setDrawerOpen(true);
  };

  const handleDragEnd = (e: DragEndEvent) => {
    if (planPending) return;
    const { active, over } = e;
    if (!over || active.id === over.id) return;
    const oldIdx = plans.findIndex((p) => p.id === active.id);
    const newIdx = plans.findIndex((p) => p.id === over.id);
    if (oldIdx < 0 || newIdx < 0) return;
    const next = arrayMove(plans, oldIdx, newIdx);
    setPlans(next);
    sortMutation.mutate(next.map((p) => p.id));
  };

  return (
    <div className="space-y-6">
      <PageHero
        title={t('plans.k009')}
        description={t('plans.k043')}
        statValue={plans.length}
        statLabel={t('plans.k009')}
        actions={
          <Button type="button" disabled={planPending} onClick={() => openDrawer(null)}>
            <Plus className="h-4 w-4" />
            <span>{t('plans.k010')}</span>
          </Button>
        }
      />

      <section className="grid grid-cols-1 divide-y divide-border min-[480px]:grid-cols-3 min-[480px]:divide-x min-[480px]:divide-y-0 overflow-hidden rounded-[1.75rem] border border-border bg-surface">
        {[
          { label: t('plans.k016'), value: plans.filter((plan) => plan.sell).length },
          { label: t('plans.k015'), value: plans.filter((plan) => plan.show).length },
          {
            label: t('plans.k014'),
            value: plans.reduce((sum, plan) => sum + plan.active_users_count, 0),
          },
        ].map((cell) => (
          <div key={cell.label} className="px-5 py-5 sm:px-7">
            <p className="font-display text-3xl leading-none font-[750] tracking-[-0.02em] text-foreground tabular-nums">
              {cell.value}
            </p>
            <p className="mt-2 text-sm font-semibold text-secondary">{cell.label}</p>
          </div>
        ))}
      </section>

      {plans.length === 0 ? (
        <div className="rounded-[1.75rem] border border-dashed border-border bg-surface px-6 py-16 text-center text-base font-medium text-secondary">
          {t('plans.k042')}
        </div>
      ) : (
        <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDragEnd}>
          <SortableContext items={plans.map((p) => p.id)} strategy={rectSortingStrategy}>
            <div className="grid grid-cols-1 gap-5 md:grid-cols-2 xl:grid-cols-3">
              {plans.map((plan) => (
                <SortablePlanCard
                  key={plan.id}
                  plan={plan}
                  quickPending={planPending}
                  onQuickUpdate={(id, patch) => {
                    if (!planPending) quickUpdateMutation.mutate({ id, patch });
                  }}
                  onEdit={openDrawer}
                  onDelete={(id) => { if (!planPending && window.confirm(t('common.confirmDelete'))) dropMutation.mutate(id); }}
                />
              ))}
            </div>
          </SortableContext>
        </DndContext>
      )}

      <Dialog open={drawerOpen} onOpenChange={(o) => { if (!o && saveMutation.isPending) return; setDrawerOpen(o); }}>
        <DrawerContent className="max-w-2xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('plans.k044', { v0: editing.id }) : t('plans.k018')}</DialogTitle>
            <DialogDescription>{t('plans.k019')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit((vals) => { if (!planPending) saveMutation.mutate(vals); })}
            className="mt-5 space-y-5 pb-6"
          >
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveMutation.isPending} className="space-y-5 min-w-0">
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label>{t('plans.k020')}</Label>
                <Input placeholder={t('plans.k021')} {...form.register('name')} />
              </div>

              <div className="space-y-1.5">
                <Label>{t('plans.k022')}</Label>
                <Select {...form.register('groupId')}>
                  <option value="">{t('plans.k023')}</option>
                  {editing?.group_id != null &&
                    !(groupsQuery.data ?? []).some(
                      (g) => g.id === editing.group_id,
                    ) && (
                      <option value={String(editing.group_id)}>
                        {t('plans.k053', { v0: `#${editing.group_id}` })}
                      </option>
                    )}
                  {(groupsQuery.data ?? []).map((g) => (
                    <option key={g.id} value={String(g.id)}>
                      {g.name}
                    </option>
                  ))}
                </Select>
              </div>

              <div className="space-y-1.5">
                <Label>{t('plans.k024')}</Label>
                <Input inputMode="decimal" className="tabular-nums" {...form.register('transferEnableGb')} />
                {editing &&
                  editing.transfer_enable_raw > 0 &&
                  editing.transfer_enable_raw < 1048576 && (
                    <p className="text-[11px] text-amber-600 dark:text-amber-400">
                      {t('plans.k054', {
                        v0: String(editing.transfer_enable_raw),
                      })}
                    </p>
                  )}
                {(() => {
                  const exact = gibStringToBytesExact(
                    form.watch('transferEnableGb') ?? '',
                  );
                  return exact !== null && exact > 0n && exact < 1048576n ? (
                    <p className="text-[11px] text-amber-600 dark:text-amber-400">
                      {t('plans.k055', { v0: exact.toString() })}
                    </p>
                  ) : null;
                })()}
              </div>

              <div className="space-y-1.5">
                <Label>{t('plans.k025')}</Label>
                <Select {...form.register('resetTrafficMethod')}>
                  <option value="">{t('plans.k026')}</option>
                  {editing?.reset_traffic_method != null &&
                    !['0', '1', '2', '3', '4', '5'].includes(
                      String(editing.reset_traffic_method),
                    ) && (
                      <option value={String(editing.reset_traffic_method)}>
                        {t('plans.k053', {
                          v0: String(editing.reset_traffic_method),
                        })}
                      </option>
                    )}
                  <option value="0">{t('plans.k027')}</option>
                  <option value="1">{t('plans.k028')}</option>
                  <option value="2">{t('plans.k029')}</option>
                  <option value="3">{t('plans.k030')}</option>
                  <option value="4">{t('plans.k031')}</option>
                  {/* Round-30 C30-P2-4 (`round30_reset_daily`):
                      daily selectable per-plan like Settings. */}
                  <option value="5">{t('settings.k239')}</option>
                </Select>
              </div>

              <div className="grid grid-cols-3 gap-2 sm:col-span-2">
                <div className="space-y-1.5">
                  <Label>{t('plans.k032')}</Label>
                  <Input type="number" {...form.register('speedLimit')} />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('plans.k033')}</Label>
                  <Input type="number" {...form.register('deviceLimit')} />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('plans.k034')}</Label>
                  <Input type="number" {...form.register('capacityLimit')} />
                </div>
              </div>

              <div className="space-y-1.5 sm:col-span-2">
                <Label>{t('plans.k035')}</Label>
                <Input placeholder={t('plans.k036')} {...form.register('tagsText')} />
                {editing &&
                  editing.tags.some(
                    (tg) => tg !== tg.trim() || tg.includes(',') || tg === '',
                  ) && (
                    <p className="text-[11px] text-amber-600 dark:text-amber-400">
                      {t('plans.k052', {
                        v0: editing.tags
                          .filter(
                            (tg) =>
                              tg !== tg.trim() || tg.includes(',') || tg === '',
                          )
                          .map((tg) => JSON.stringify(tg))
                          .join(', '),
                      })}
                    </p>
                  )}
              </div>
            </div>

            {/* 8 Period Prices */}
            <div className="space-y-3 border-t border-border pt-4">
              <h3 className="text-base font-[700] text-foreground">
                {t('plans.k041')}
              </h3>
              <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
                {PLAN_PERIOD_KEYS.map((key) => (
                  <div key={key} className="space-y-1">
                    <Label>{planPeriodLabel(key)}</Label>
                    <Input
                      inputMode="decimal"
                      placeholder={t('plans.k037')}
                      className="tabular-nums"
                      {...form.register(key)}
                    />
                  </div>
                ))}
              </div>
              {editing &&
                Object.entries(editing.prices).filter(
                  ([k]) =>
                    ![
                      ...PLAN_PERIOD_KEYS,
                      'monthly', 'quarterly', 'half_yearly', 'yearly',
                      'two_yearly', 'three_yearly', 'onetime',
                      'reset_traffic',
                    ].includes(k),
                ).length > 0 && (
                  <div className="space-y-1.5">
                    <p className="text-[11px] text-amber-600 dark:text-amber-400">
                      {t('plans.k049', {
                        v0: Object.entries(editing.prices)
                          .filter(
                            ([k]) =>
                              ![
                                ...PLAN_PERIOD_KEYS,
                                'monthly', 'quarterly', 'half_yearly',
                                'yearly', 'two_yearly', 'three_yearly',
                                'onetime', 'reset_traffic',
                              ].includes(k),
                          )
                          .map(([k, v]) => `${k}=${v}`)
                          .join(', '),
                      })}
                    </p>
                    <div className="flex flex-wrap gap-1.5">
                      {Object.keys(editing.prices)
                        .filter(
                          (k) =>
                            ![
                              ...PLAN_PERIOD_KEYS,
                              'monthly', 'quarterly', 'half_yearly',
                              'yearly', 'two_yearly', 'three_yearly',
                              'onetime', 'reset_traffic',
                            ].includes(k),
                        )
                        .map((k) => (
                          <Button
                            key={k}
                            type="button"
                            variant="outline"
                            size="sm"
                            onClick={() =>
                              setDeletedUnknownPrices((prev) => {
                                const next = new Set(prev);
                                if (next.has(k)) next.delete(k);
                                else next.add(k);
                                return next;
                              })
                            }
                          >
                            {k}:{' '}
                            {deletedUnknownPrices.has(k)
                              ? t('plans.k051')
                              : t('plans.k050')}
                          </Button>
                        ))}
                    </div>
                  </div>
                )}
            </div>

            <div className="space-y-1.5 border-t border-border pt-4">
              <Label>{t('plans.k038')}</Label>
              <Textarea
                rows={5}
                placeholder={t('plans.k046')}
                {...form.register('content')}
              />
            </div>

            {editing && (
              <label className="flex min-h-11 items-center gap-3 rounded-xl border border-border bg-subtle/40 p-4 text-sm font-semibold cursor-pointer">
                <Switch
                  checked={form.watch('forceUpdate')}
                  onCheckedChange={(v) => form.setValue('forceUpdate', v)}
                />
                <span>{t('plans.k039')}</span>
              </label>
            )}

            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button type="button" variant="outline" disabled={saveMutation.isPending} onClick={() => { if (!saveMutation.isPending) setDrawerOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={planPending}>
                {t('plans.k040')}
              </Button>
            </div>
            </fieldset>
          </form>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
