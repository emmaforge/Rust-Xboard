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
  verticalListSortingStrategy,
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
  parseYuanToCents,
  planPeriodLabel,
} from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

const planFormSchema = z.object({
  name: z.string().trim().min(1, t('plans.k001')),
  groupId: z.string(),
  transferEnableGb: z.coerce.number<number>().int().min(1, t('plans.k002')),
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
  onQuickUpdate,
  onEdit,
  onDelete,
}: {
  plan: Schemas['AdminPlanDto'];
  onQuickUpdate: (id: number, patch: { show?: boolean; sell?: boolean; renew?: boolean }) => void;
  onEdit: (plan: Schemas['AdminPlanDto']) => void;
  onDelete: (id: number) => void;
}) {
  const { attributes, listeners, setNodeRef, transform, transition } = useSortable({
    id: plan.id,
  });

  const firstPriceEntry = Object.entries(plan.prices)[0];

  return (
    <tr
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className="hover:bg-subtle/35 transition-colors duration-150"
    >
      <td className="px-3 py-3 w-10">
        <button
          type="button"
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
      </td>
      <td className="px-3 py-3 font-medium text-foreground">{plan.transfer_enable} GB</td>
      <td className="px-3 py-3 text-xs text-secondary">
        {firstPriceEntry
          ? `${formatCents(firstPriceEntry[1])} / ${planPeriodLabel(firstPriceEntry[0])}`
          : '—'}
      </td>
      <td className="px-3 py-3 text-xs">
        <span className="font-semibold text-foreground">{plan.active_users_count}</span>
        <span className="text-muted"> / {plan.users_count}</span>
      </td>
      <td className="px-3 py-3">
        <Switch
          checked={plan.show}
          onCheckedChange={(v) => onQuickUpdate(plan.id, { show: v })}
        />
      </td>
      <td className="px-3 py-3">
        <Switch
          checked={plan.sell}
          onCheckedChange={(v) => onQuickUpdate(plan.id, { sell: v })}
        />
      </td>
      <td className="px-3 py-3">
        <Switch
          checked={plan.renew}
          onCheckedChange={(v) => onQuickUpdate(plan.id, { renew: v })}
        />
      </td>
      <td className="px-3 py-3 text-right">
        <div className="inline-flex items-center gap-1">
          <Button type="button" variant="ghost" size="icon" onClick={() => onEdit(plan)}>
            <Edit3 className="h-3.5 w-3.5" />
          </Button>
          <Button type="button" variant="ghost" size="icon" onClick={() => onDelete(plan.id)}>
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

  const [plans, setPlans] = useState<Schemas['AdminPlanDto'][]>([]);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['AdminPlanDto'] | null>(null);

  const sensors = useSensors(useSensor(PointerSensor, { activationConstraint: { distance: 5 } }));

  const form = useForm<PlanFormValues>({
    resolver: zodResolver(planFormSchema),
    defaultValues: {
      name: '',
      groupId: '',
      transferEnableGb: 100,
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
      const prices: Record<string, string | null> = {};
      for (const periodKey of PLAN_PERIOD_KEYS) {
        const raw = values[periodKey].trim();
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

      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plan/save', {
          params: { path: adminPathParams() },
          body: {
            id: editing?.id ?? null,
            name: values.name,
            group_id: values.groupId ? Number.parseInt(values.groupId, 10) : null,
            transfer_enable: values.transferEnableGb,
            speed_limit: values.speedLimit.trim()
              ? Number.parseInt(values.speedLimit, 10)
              : null,
            device_limit: values.deviceLimit.trim()
              ? Number.parseInt(values.deviceLimit, 10)
              : null,
            capacity_limit: values.capacityLimit.trim()
              ? Number.parseInt(values.capacityLimit, 10)
              : null,
            reset_traffic_method: values.resetTrafficMethod
              ? Number.parseInt(values.resetTrafficMethod, 10)
              : null,
            tags: values.tagsText
              .split(',')
              .map((t) => t.trim())
              .filter(Boolean),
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

  const openDrawer = (plan: Schemas['AdminPlanDto'] | null) => {
    setEditing(plan);
    form.reset({
      name: plan?.name ?? '',
      groupId: plan?.group_id ? String(plan.group_id) : '',
      transferEnableGb: plan?.transfer_enable ?? 100,
      speedLimit: plan?.speed_limit ? String(plan.speed_limit) : '',
      deviceLimit: plan?.device_limit ? String(plan.device_limit) : '',
      capacityLimit: plan?.capacity_limit ? String(plan.capacity_limit) : '',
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
    <div className="space-y-5">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('plans.k009')}</h1>
          <p className="text-xs text-secondary">
            {t('plans.k043')}
          </p>
        </div>

        <Button type="button" onClick={() => openDrawer(null)}>
          <Plus className="h-4 w-4" />
          <span>{t('plans.k010')}</span>
        </Button>
      </div>

      <div className="overflow-hidden rounded-xl border border-border bg-surface">
        <div className="overflow-x-auto">
          <DndContext
            sensors={sensors}
            collisionDetection={closestCenter}
            onDragEnd={handleDragEnd}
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
                        onQuickUpdate={(id, patch) => quickUpdateMutation.mutate({ id, patch })}
                        onEdit={openDrawer}
                        onDelete={(id) => dropMutation.mutate(id)}
                      />
                    ))}
                  </SortableContext>
                )}
              </tbody>
            </table>
          </DndContext>
        </div>
      </div>

      <Dialog open={drawerOpen} onOpenChange={setDrawerOpen}>
        <DrawerContent className="max-w-2xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('plans.k044', { v0: editing.id }) : t('plans.k018')}</DialogTitle>
            <DialogDescription>{t('plans.k019')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit((vals) => saveMutation.mutate(vals))}
            className="mt-5 space-y-5 pb-6"
          >
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label>{t('plans.k020')}</Label>
                <Input placeholder={t('plans.k021')} {...form.register('name')} />
              </div>

              <div className="space-y-1.5">
                <Label>{t('plans.k022')}</Label>
                <Select {...form.register('groupId')}>
                  <option value="">{t('plans.k023')}</option>
                  {(groupsQuery.data ?? []).map((g) => (
                    <option key={g.id} value={String(g.id)}>
                      {g.name}
                    </option>
                  ))}
                </Select>
              </div>

              <div className="space-y-1.5">
                <Label>{t('plans.k024')}</Label>
                <Input type="number" className="tabular-nums" {...form.register('transferEnableGb')} />
              </div>

              <div className="space-y-1.5">
                <Label>{t('plans.k025')}</Label>
                <Select {...form.register('resetTrafficMethod')}>
                  <option value="">{t('plans.k026')}</option>
                  <option value="0">{t('plans.k027')}</option>
                  <option value="1">{t('plans.k028')}</option>
                  <option value="2">{t('plans.k029')}</option>
                  <option value="3">{t('plans.k030')}</option>
                  <option value="4">{t('plans.k031')}</option>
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
              <Button type="button" variant="outline" onClick={() => setDrawerOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={saveMutation.isPending}>
                {t('plans.k040')}
              </Button>
            </div>
          </form>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
