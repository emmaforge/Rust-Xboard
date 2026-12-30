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
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Copy, Edit3, GripVertical, Plus, Trash2 } from 'lucide-react';
import { type FormEvent, useEffect, useRef, useState } from 'react';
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
import { Input, Select } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { copyTextToClipboard } from '@/lib/clipboard';
import { centsToYuanString, formatCents, parseYuanToCents } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

function SortablePaymentRow({
  item,
  onToggle,
  onEdit,
  onDelete,
  onCopyUrl,
}: {
  item: Schemas['AdminPaymentDto'];
  onToggle: (id: number) => void;
  onEdit: (item: Schemas['AdminPaymentDto']) => void;
  onDelete: (id: number) => void;
  onCopyUrl: (url: string) => void;
}) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id: item.id,
  });

  return (
    <article
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`flex flex-col gap-5 px-6 py-6 sm:px-7 lg:flex-row lg:items-center ${
        isDragging ? 'bg-subtle opacity-80' : item.enable ? '' : 'opacity-60'
      }`}
    >
      <div className="flex min-w-0 flex-1 items-center gap-4">
        <button
          type="button"
          aria-label={item.name}
          className="flex h-11 w-11 shrink-0 cursor-grab items-center justify-center rounded-xl text-secondary hover:bg-subtle hover:text-foreground active:cursor-grabbing"
          {...attributes}
          {...listeners}
        >
          <GripVertical className="h-5 w-5" />
        </button>
        <span
          className={`h-12 w-1.5 shrink-0 rounded-full ${item.enable ? 'bg-brand' : 'bg-subtle'}`}
          aria-hidden="true"
        />
        <div className="min-w-0">
          <h2 className="truncate text-[1.375rem] leading-tight font-[750] tracking-[-0.02em] text-foreground">
            {item.name}
          </h2>
          <p className="mt-1 text-sm font-semibold text-secondary tabular-nums">
            #{item.id} · {item.enable ? t('common.enable') : t('marketing.k102')}
          </p>
        </div>
      </div>

      <div className="shrink-0 lg:w-52 lg:border-l lg:border-border lg:pl-6">
        <p className="text-sm font-semibold text-secondary">{t('payments.k009')}</p>
        <p className="mt-1 text-lg font-[750] text-foreground tabular-nums">
          {item.handling_fee_fixed ? formatCents(item.handling_fee_fixed) : '¥0.00'}
          <span className="font-semibold text-secondary"> + {item.handling_fee_percent ?? 0}%</span>
        </p>
      </div>

      <div className="flex shrink-0 flex-wrap items-center gap-2">
        <Button
          type="button"
          variant="outline"
          className="h-11 px-4"
          onClick={() => onCopyUrl(item.notify_url)}
        >
          <Copy className="h-4 w-4" />
          <span>{t('payments.k001')}</span>
        </Button>
        <label className="inline-flex min-h-11 cursor-pointer items-center gap-2.5 rounded-xl border border-border px-3.5 text-sm font-semibold">
          <Switch checked={item.enable} onCheckedChange={() => onToggle(item.id)} />
          <span>{t('common.enable')}</span>
        </label>
        <Button aria-label={t('common.edit')} title={t('common.edit')} type="button" variant="ghost" size="icon" className="h-11 w-11" onClick={() => onEdit(item)}>
          <Edit3 className="h-4.5 w-4.5" />
        </Button>
        <Button aria-label={t('common.delete')} title={t('common.delete')} type="button" variant="ghost" size="icon" className="h-11 w-11" onClick={() => onDelete(item.id)}>
          <Trash2 className="h-4.5 w-4.5 text-danger" />
        </Button>
      </div>
    </article>
  );
}

const DRIVER_DISPLAY_KEYS: Record<string, string> = {
  AlipayF2f: 'payments.k028', EPay: 'payments.k029', Stripe: 'payments.k030',
  BTCPay: 'payments.k031', Coinbase: 'payments.k032', CoinPayments: 'payments.k033', MGate: 'payments.k034',
};
function bpsToPercentExact(bps: number): string {
  const sign = bps < 0 ? '-' : '';
  const abs = Math.abs(Math.trunc(bps));
  const whole = Math.floor(abs / 100);
  const frac = abs % 100;
  return frac === 0
    ? `${sign}${whole}`
    : `${sign}${whole}.${String(frac).padStart(2, '0').replace(/0$/, '')}`;
}
function driverDisplayName(driver: string): string {
  return t(Object.hasOwn(DRIVER_DISPLAY_KEYS, driver) ? DRIVER_DISPLAY_KEYS[driver] : 'payments.k035');
}

export function PaymentsPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [items, setItems] = useState<Schemas['AdminPaymentDto'][]>([]);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['AdminPaymentDto'] | null>(null);

  const [name, setName] = useState('');
  const [driver, setDriver] = useState('AlipayF2f');
  const [icon, setIcon] = useState('');
  const [notifyDomain, setNotifyDomain] = useState('');
  const [feeFixedYuan, setFeeFixedYuan] = useState('');
  const [feePercent, setFeePercent] = useState('');
  const [driverConfig, setDriverConfig] = useState<Record<string, string>>({});

  const sensors = useSensors(useSensor(PointerSensor, { activationConstraint: { distance: 5 } }));

  const paymentsQuery = useQuery({
    queryKey: ['admin', 'payments'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/payment/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const methodsQuery = useQuery({
    queryKey: ['admin', 'payment-drivers'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/payment/getPaymentMethods', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const formSchemaQuery = useQuery({
    queryKey: ['admin', 'payment-form', driver, editing?.id ?? null],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/payment/getPaymentForm', {
          params: { path: adminPathParams() },
          body: { payment: driver, id: editing?.id ?? null },
        }),
      ),
    enabled: drawerOpen && Boolean(driver),
  });

  useEffect(() => {
    if (paymentsQuery.data) setItems(paymentsQuery.data);
  }, [paymentsQuery.data]);

  // C7-P1-4: refill only when driver/editing identity changes;
  // a refetch must not overwrite unsaved credential edits.
  const filledKeyRef = useRef<string | null>(null);
  // Round-24 form4: initial filled config text, so save can
  // overlay only edited keys onto the stored config object
  // (unknown keys + non-string values survive a rename).
  const filledCfgRef = useRef<Record<string, string>>({});
  useEffect(() => {
    if (!formSchemaQuery.data) return;
    const fillKey = `${driver}:${editing?.id ?? 'new'}`;
    if (filledKeyRef.current === fillKey) return;
    filledKeyRef.current = fillKey;
    const nextCfg: Record<string, string> = {};
    const existingObj =
      editing &&
      editing.payment === driver &&
      typeof editing.config === 'object' &&
      editing.config !== null
        ? (editing.config as Record<string, unknown>)
        : {};

    for (const [key, meta] of Object.entries(formSchemaQuery.data)) {
      const existingVal = existingObj[key] ?? meta.value;
      nextCfg[key] =
        typeof existingVal === 'string'
          ? existingVal
          : existingVal !== null && existingVal !== undefined
            ? String(existingVal)
            : '';
    }
    filledCfgRef.current = nextCfg;
    setDriverConfig(nextCfg);
  }, [driver, editing, formSchemaQuery.data]);

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'payments'] });
  };

  const sortMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/payment/sort', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (affected) => {
      invalidate();
      if (affected === 0) {
        toast.error(t('payments.k027'));
        return;
      }
      toast.success(t('payments.k002', { count: affected }));
    },
    onError: () => invalidate(),
  });

  const toggleMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/payment/show', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: invalidate,
  });

  const dropMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/payment/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      invalidate();
      toast.success(t('payments.k003'));
    },
  });

  const saveMutation = useMutation({
    mutationFn: async () => {
      if (!formSchemaQuery.isSuccess) throw new ApiRequestError(t('common.loadFailed'));
      // Round-9 C9-P1-3: strict fee parsing (invalid/negative
      // must error, never silently clear the fee).
      const feeFixedUntouched =
        editing !== null &&
        feeFixedYuan ===
          (editing.handling_fee_fixed !== null &&
          editing.handling_fee_fixed !== undefined
            ? centsToYuanString(editing.handling_fee_fixed)
            : '');
      const feeFixed = feeFixedUntouched
        ? (editing?.handling_fee_fixed ?? null)
        : feeFixedYuan.trim()
          ? parseYuanToCents(feeFixedYuan)
          : null;
      if (
        !feeFixedUntouched &&
        feeFixedYuan.trim() &&
        (feeFixed === null || feeFixed < 0 || feeFixed > 10_000_000)
      ) {
        throw new ApiRequestError(t('payments.k036'));
      }
      // Round-10 C10-P2-4: strict percent (no 1e2/0x10, max two
      // decimals like the backend bps conversion).
      const feePctRaw = feePercent.trim();
      const feePct = feePctRaw ? Number(feePctRaw) : null;
      // Round-24 form4: a legacy >2-decimal percent carried
      // verbatim does not block a rename.
      const feePctUntouchedLegacy =
        editing !== null &&
        ((editing.handling_fee_percent_bps !== null &&
          editing.handling_fee_percent_bps !== undefined &&
          feePctRaw === bpsToPercentExact(editing.handling_fee_percent_bps)) ||
          (editing.handling_fee_percent !== null &&
            editing.handling_fee_percent !== undefined &&
            feePctRaw === String(editing.handling_fee_percent)));
      if (
        feePct !== null &&
        !feePctUntouchedLegacy &&
        (!/^\d+(?:\.\d{1,2})?$/.test(feePctRaw) ||
          !Number.isFinite(feePct) ||
          feePct < 0 ||
          feePct > 100)
      ) {
        throw new ApiRequestError(t('payments.k036'));
      }
      // Round-25 (`round25_payment_fee_exact`): non-object
      // stored config carries verbatim while untouched;
      // schema defaults are not inserted into an existing
      // same-driver config on rename.
      const configEdited = Object.entries(driverConfig).some(
        ([k, v]) => filledCfgRef.current[k] !== v,
      );
      const storedNonObjectConfig =
        editing &&
        editing.payment === driver &&
        (typeof editing.config !== 'object' ||
          editing.config === null ||
          Array.isArray(editing.config))
          ? editing.config
          : undefined;
      const configOut: Record<string, unknown> =
        editing && editing.payment === driver &&
        typeof editing.config === 'object' && editing.config !== null &&
        !Array.isArray(editing.config)
          ? { ...(editing.config as Record<string, unknown>) }
          : {};
      for (const [k, v] of Object.entries(driverConfig)) {
        if (
          filledCfgRef.current[k] !== v ||
          (!(k in configOut) && !(editing && editing.payment === driver))
        ) {
          configOut[k] = v;
        }
      }
      const configPayload =
        storedNonObjectConfig !== undefined && !configEdited
          ? storedNonObjectConfig
          : configOut;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/payment/save', {
          params: { path: adminPathParams() },
          body: {
            id: editing?.id ?? null,
            name: name.trim(),
            payment: driver,
            icon: icon.trim() || null,
            notify_domain: notifyDomain.trim() || null,
            handling_fee_fixed: feeFixed,
            handling_fee_percent: feePct === null ? null : String(feePct),
            config: configPayload,
          },
        }),
      );
    },
    onSuccess: () => {
      setDrawerOpen(false);
      invalidate();
      toast.success(t('payments.k004'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    },
  });

  // Round-14 C14-P2-6: one mutex for sort/toggle/drop/save.
  const paymentMutex = useActionMutex();
  const paymentPending = useMutexPendingList(paymentMutex, 'payments', [
    sortMutation.isPending,
    toggleMutation.isPending,
    dropMutation.isPending,
    saveMutation.isPending,
  ]);

  const openModal = (item: Schemas['AdminPaymentDto'] | null) => {
    if (paymentPending) return;
    // C7-P1-4: never carry the previous channel's config in.
    setDriverConfig({});
    filledKeyRef.current = null;
    setEditing(item);
    setName(item?.name ?? '');
    setDriver(item?.payment ?? methodsQuery.data?.[0] ?? 'AlipayF2f');
    setIcon(item?.icon ?? '');
    setNotifyDomain(item?.notify_domain ?? '');
    setFeeFixedYuan(
      item?.handling_fee_fixed !== null && item?.handling_fee_fixed !== undefined
        ? centsToYuanString(item.handling_fee_fixed)
        : '',
    );
    setFeePercent(
      item?.handling_fee_percent_bps !== null &&
        item?.handling_fee_percent_bps !== undefined
        ? bpsToPercentExact(item.handling_fee_percent_bps)
        : item?.handling_fee_percent !== null &&
            item?.handling_fee_percent !== undefined
          ? String(item.handling_fee_percent)
          : '',
    );
    setDrawerOpen(true);
  };

  const handleDragEnd = (e: DragEndEvent) => {
    if (paymentPending) return;
    const { active, over } = e;
    if (!over || active.id === over.id) return;
    const oldIdx = items.findIndex((i) => i.id === active.id);
    const newIdx = items.findIndex((i) => i.id === over.id);
    if (oldIdx < 0 || newIdx < 0) return;
    const next = arrayMove(items, oldIdx, newIdx);
    setItems(next);
    sortMutation.mutate(next.map((i) => i.id));
  };

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (paymentPending || !name.trim()) return;
    saveMutation.mutate();
  };

  return (
    <div className="space-y-6">
      <PageHero
        title={t('payments.k005')}
        description={t('payments.k024')}
        statValue={items.filter((i) => i.enable).length}
        statLabel={t('common.enable')}
        actions={
          <Button type="button" disabled={paymentPending} onClick={() => openModal(null)}>
            <Plus className="h-4 w-4" />
            <span>{t('payments.k006')}</span>
          </Button>
        }
      />

      <section className="grid grid-cols-1 divide-y divide-border min-[480px]:grid-cols-3 min-[480px]:divide-x min-[480px]:divide-y-0 overflow-hidden rounded-[1.75rem] border border-border bg-surface">
        {[
          { label: t('payments.k005'), value: items.length },
          { label: t('common.enable'), value: items.filter((i) => i.enable).length },
          {
            label: t('operator.disabledChannels'),
            value: items.filter((i) => !i.enable).length,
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

      {items.length > 0 && !items.some((i) => i.enable) && (
        <p role="alert" className="rounded-xl border border-danger/40 bg-danger/10 px-5 py-4 font-semibold text-danger">{t('operator.noChannel')}</p>
      )}
      <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
        {items.length === 0 ? (
          <div className="px-6 py-16 text-center text-base font-medium text-secondary">
            {t('payments.k025')}
          </div>
        ) : (
          <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDragEnd}>
            <SortableContext items={items.map((i) => i.id)} strategy={verticalListSortingStrategy}>
              <div className="divide-y divide-border">
                {items.map((item) => (
                  <SortablePaymentRow
                    key={item.id}
                    item={item}
                    onToggle={(id) => { if (!paymentPending) toggleMutation.mutate(id); }}
                    onEdit={openModal}
                    onDelete={(id) => { if (!paymentPending && window.confirm(t('common.confirmDelete'))) dropMutation.mutate(id); }}
                    onCopyUrl={async (url) => {
                      const ok = await copyTextToClipboard(url);
                      if (ok) {
                        toast.success(t('payments.k011'));
                      } else {
                        toast.error(t('settings.k102'));
                      }
                    }}
                  />
                ))}
              </div>
            </SortableContext>
          </DndContext>
        )}
      </section>

      <Dialog open={drawerOpen} onOpenChange={(o) => { if (!o && saveMutation.isPending) return; setDrawerOpen(o); }}>
        <DrawerContent className="max-w-xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('payments.k012') : t('payments.k013')}</DialogTitle>
            <DialogDescription>
              {t('payments.k024')}
            </DialogDescription>
          </DialogHeader>

          <form onSubmit={handleSubmit} className="mt-5 space-y-4">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveMutation.isPending} className="space-y-4 min-w-0">
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label>{t('payments.k014')}</Label>
                <Input
                  required
                  placeholder={t('payments.k015')}
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                />
              </div>

              <div className="space-y-1.5">
                <Label>{t('payments.k016')}</Label>
                <Select value={driver} onChange={(e) => { setDriverConfig({}); filledKeyRef.current = null; setDriver(e.target.value); }}>
                  {!(methodsQuery.data ?? []).includes(driver) && driver && (
                    <option value={driver}>{driver}</option>
                  )}
                  {(methodsQuery.data ?? ['AlipayF2f', 'EPay', 'Stripe', 'BTCPay', 'Coinbase', 'CoinPayments', 'MGate']).map(
                    (m) => (
                      <option key={m} value={m}>
                        {driverDisplayName(m)}
                      </option>
                    ),
                  )}
                </Select>
              </div>

              <div className="space-y-1.5">
                <Label>{t('payments.k017')}</Label>
                <Input
                  placeholder="0.00"
                  value={feeFixedYuan}
                  onChange={(e) => setFeeFixedYuan(e.target.value)}
                />
              </div>

              <div className="space-y-1.5">
                <Label>{t('payments.k018')}</Label>
                <Input
                  placeholder="2.5"
                  value={feePercent}
                  onChange={(e) => setFeePercent(e.target.value)}
                />
              </div>

              <div className="space-y-1.5">
                <Label>{t('payments.k019')}</Label>
                <Input value={icon} onChange={(e) => setIcon(e.target.value)} />
              </div>

              <div className="space-y-1.5">
                <Label>{t('payments.k020')}</Label>
                <Input
                  placeholder="https://pay-callback.example.com"
                  value={notifyDomain}
                  onChange={(e) => setNotifyDomain(e.target.value)}
                />
              </div>
            </div>

            {editing &&
              editing.payment === driver &&
              (typeof editing.config !== 'object' ||
                editing.config === null ||
                Array.isArray(editing.config)) && (
                <p className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm text-amber-700 dark:text-amber-300">
                  {t('payments.k037')}
                </p>
              )}
            {/* Dynamic Driver Credential Fields */}
            <div className="space-y-3 border-t border-border pt-4">
              <h3 className="text-base font-[700] text-foreground">
                {t('payments.k023', { v0: driverDisplayName(driver) })}
              </h3>

              {formSchemaQuery.isLoading ? (
                <p className="text-sm font-medium text-secondary">{t('payments.k021')}</p>
              ) : (
                Object.entries(formSchemaQuery.data ?? {}).map(([fieldKey, meta]) => (
                  <div key={fieldKey} className="space-y-1.5">
                    <Label>{meta.label || fieldKey}</Label>
                    {meta.type === 'select' && meta.options.length > 0 ? (
                      <Select
                        value={driverConfig[fieldKey] ?? ''}
                        onChange={(e) =>
                          setDriverConfig((prev) => ({ ...prev, [fieldKey]: e.target.value }))
                        }
                      >
                        {(driverConfig[fieldKey] ?? '') !== '' &&
                          !meta.options.map(String).includes(driverConfig[fieldKey]) && (
                            <option value={driverConfig[fieldKey]}>
                              {driverConfig[fieldKey]}
                            </option>
                          )}
                        {meta.options.map((opt) => {
                          const strOpt = String(opt);
                          return (
                            <option key={strOpt} value={strOpt}>
                              {strOpt}
                            </option>
                          );
                        })}
                      </Select>
                    ) : (
                      <Input
                        placeholder={meta.placeholder || fieldKey}
                        className="font-mono text-xs"
                        value={driverConfig[fieldKey] ?? ''}
                        onChange={(e) =>
                          setDriverConfig((prev) => ({ ...prev, [fieldKey]: e.target.value }))
                        }
                      />
                    )}
                    {meta.description && (
                      <p className="text-[13px] font-medium text-secondary">{meta.description}</p>
                    )}
                  </div>
                ))
              )}
            </div>

            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button type="button" variant="outline" disabled={saveMutation.isPending} onClick={() => { if (!saveMutation.isPending) setDrawerOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={paymentPending || !formSchemaQuery.isSuccess}>
                {t('payments.k022')}
              </Button>
            </div>
            </fieldset>
          </form>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
