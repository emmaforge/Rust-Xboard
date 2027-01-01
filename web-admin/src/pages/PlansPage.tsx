import {
  closestCenter,
  DndContext,
  PointerSensor,
  useSensor,
  useSensors,
} from '@dnd-kit/core';
import {
  SortableContext,
  useSortable,
  verticalListSortingStrategy,
} from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Edit3, GripVertical, Plus, Trash2 } from 'lucide-react';
import { useState } from 'react';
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
  formatCents,
  PLAN_PERIOD_KEYS,
  parseStrictNonNegativeInt,
  planPeriodLabel,
} from '@/lib/format';
import { preparePrices, priceFields, unknownPrices } from '@/lib/plan-prices';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useAdminSort } from '@/lib/use-admin-sort';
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

function SortablePlanRow({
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

  return (
    <tr
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={isDragging ? 'bg-subtle opacity-80' : 'hover:bg-subtle/35 transition-colors duration-150'}
    >
      <td className="px-3 py-3 w-10">
        <button
          type="button"
          aria-label={plan.name}
          className="text-muted hover:text-foreground cursor-grab active:cursor-grabbing"
          {...attributes}
          {...listeners}
        >
          <GripVertical className="h-4 w-4" />
        </button>
      </td>
      <td className="px-3 py-3 font-mono text-xs text-secondary">#{plan.id}</td>
      <td className="px-3 py-3">
        <div className="font-medium text-foreground">{plan.name}</div>
        <div className="text-xs text-muted">{plan.group?.name ?? t('plans.k003')}</div>
        {plan.tags.length > 0 && (
          <div className="mt-1 flex flex-wrap gap-1">
            {plan.tags.map(tag => <span className="rounded bg-brand-soft px-1.5 py-0.5 text-[11px] text-brand" key={tag}>{tag}</span>)}
          </div>
        )}
      </td>
      <td className="px-3 py-3 font-medium text-foreground">
        {bytesToGibExactString(plan.transfer_enable_bytes ?? plan.transfer_enable * 1073741824)} GB
        {plan.transfer_enable_raw > 0 && plan.transfer_enable_raw < 1048576 && (
          <div className="text-[11px] font-normal text-amber-600 dark:text-amber-400">
            {t('plans.k054', { v0: String(plan.transfer_enable_raw) })}
          </div>
        )}
      </td>
      <td className="px-3 py-3 text-xs text-secondary">
        {priceEntries.length === 0 ? '—' : priceEntries.map(([period, cents]) => (
          <div key={period}>{formatCents(cents)} / {planPeriodLabel(period)}</div>
        ))}
      </td>
      <td className="px-3 py-3 text-xs">
        <span className="font-semibold text-foreground">{plan.active_users_count}</span>
        <span className="text-muted"> / {plan.users_count}</span>
      </td>
      <td className="px-3 py-3">
        <Switch
          aria-label={t('plans.k015')}
          checked={plan.show}
          disabled={quickPending}
          onCheckedChange={(v) => onQuickUpdate(plan.id, { show: v })}
        />
      </td>
      <td className="px-3 py-3">
        <Switch
          aria-label={t('plans.k016')}
          checked={plan.sell}
          disabled={quickPending}
          onCheckedChange={(v) => onQuickUpdate(plan.id, { sell: v })}
        />
      </td>
      <td className="px-3 py-3">
        <Switch
          aria-label={t('plans.k017')}
          checked={plan.renew}
          disabled={quickPending}
          onCheckedChange={(v) => onQuickUpdate(plan.id, { renew: v })}
        />
      </td>
      <td className="px-3 py-3 text-right">
        <div className="inline-flex items-center gap-1">
          <Button aria-label={t('common.edit')} title={t('common.edit')} type="button" variant="ghost" size="icon" onClick={() => onEdit(plan)}>
            <Edit3 className="h-3.5 w-3.5" />
          </Button>
          <Button aria-label={t('common.delete')} title={t('common.delete')} type="button" variant="ghost" size="icon" onClick={() => onDelete(plan.id)}>
            <Trash2 className="h-3.5 w-3.5 text-danger" />
          </Button>
        </div>
      </td>
    </tr>
  );
}

export function PlansPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['AdminPlanDto'] | null>(null);
  const [deletedUnknownPrices, setDeletedUnknownPrices] = useState<Set<string>>(
    new Set(),
  );

  const unknown = unknownPrices(editing?.prices);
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
      ...priceFields(),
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

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'plans'] });
  };

  const sortMutation = useAdminSort(plansQuery.data, {
    queryKey: ['admin', 'plans'],
    resource: 'plan',
    success: count => t('plans.k004', { count }),
    empty: t('plans.k047'),
  });
  const plans = sortMutation.rows;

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
      const result = preparePrices(values, editing?.prices, deletedUnknownPrices);
      if (result.invalid) {
        throw new ApiRequestError(t('plans.k045', { v0: planPeriodLabel(result.invalid) }));
      }
      const { prices, verbatim: pricesVerbatim } = result;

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
              exactBytes ?? 0n,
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
      ...priceFields(plan?.prices),
    });
    setDrawerOpen(true);
  };

  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('plans.k009')}</h1>
          <p className="text-xs text-secondary">
            {t('plans.k043')}
          </p>
        </div>

        <Button type="button" disabled={planPending} onClick={() => openDrawer(null)}>
          <Plus className="h-4 w-4" />
          <span>{t('plans.k010')}</span>
        </Button>
      </div>

      <div className="overflow-hidden rounded-xl border border-border bg-surface">
        <div className="overflow-x-auto">
          <DndContext
            sensors={sensors}
            collisionDetection={closestCenter}
            onDragEnd={event => { if (!planPending) sortMutation.move(event); }}
          >
            <table className="w-full text-left text-sm">
              <thead>
                <tr className="border-b border-border bg-subtle/45 text-xs font-medium text-secondary">
                  <th className="px-3 py-3 w-10" />
                  <th className="px-3 py-3">ID</th>
                  <th className="px-3 py-3">{t('plans.k011')}</th>
                  <th className="px-3 py-3">{t('plans.k012')}</th>
                  <th className="px-3 py-3">{t('plans.k013')}</th>
                  <th className="px-3 py-3">{t('plans.k014')}</th>
                  <th className="px-3 py-3">{t('plans.k015')}</th>
                  <th className="px-3 py-3">{t('plans.k016')}</th>
                  <th className="px-3 py-3">{t('plans.k017')}</th>
                  <th className="px-3 py-3 text-right">{t('common.actions')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border tabular-nums">
                {plans.length === 0 ? (
                  <tr>
                    <td colSpan={10} className="px-4 py-10 text-center text-secondary">
                      {t('plans.k042')}
                    </td>
                  </tr>
                ) : (
                  <SortableContext
                    items={plans.map((p) => p.id)}
                    strategy={verticalListSortingStrategy}
                  >
                    {plans.map((plan) => (
                      <SortablePlanRow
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
                  </SortableContext>
                )}
              </tbody>
            </table>
          </DndContext>
        </div>
      </div>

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
              <h3 className="text-xs font-semibold text-foreground">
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
              {unknown.length > 0 && (
                <div className="space-y-1.5">
                  <p className="text-[11px] text-amber-600 dark:text-amber-400">
                    {t('plans.k049', {
                      v0: unknown
                        .map(([k, v]) => `${k}=${v}`)
                        .join(', '),
                    })}
                  </p>
                  <div className="flex flex-wrap gap-1.5">
                    {unknown.map(([k]) => (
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
              <label className="flex items-center gap-2 rounded-lg border border-border bg-subtle/40 p-3 text-xs font-medium cursor-pointer">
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
