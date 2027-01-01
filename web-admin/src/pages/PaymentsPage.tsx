import {
  closestCenter,
  DndContext,
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
} from '@dnd-kit/core';
import {
  SortableContext,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
} from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Copy, Edit3, GripVertical, Plus, Trash2 } from 'lucide-react';
import { type FormEvent, useEffect, useId, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { LoadError } from '@/components/LoadError';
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
import { useAdminSort } from '@/lib/use-admin-sort';

const paymentsKey = ['admin', 'payments'] as const;
function requirePaymentReceipt(value: unknown) {
  if (value !== true) throw new ApiRequestError(t('payments.unconfirmed'));
}

function SortablePaymentRow({
  item,
  actionsDisabled,
  onToggle,
  onEdit,
  onDelete,
  onCopyUrl,
}: {
  item: Schemas['AdminPaymentDto'];
  actionsDisabled: boolean;
  onToggle: (id: number) => void;
  onEdit: (item: Schemas['AdminPaymentDto'], opener: HTMLButtonElement) => void;
  onDelete: (id: number) => void;
  onCopyUrl: (url: string) => void;
}) {
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id: item.id,
    disabled: actionsDisabled,
  });

  return (
    <tr
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={isDragging ? 'bg-subtle opacity-80 transition-colors duration-150' : 'hover:bg-subtle/35 transition-colors duration-150'}
    >
      <td className="px-3 py-3 w-10">
        <button
          ref={setActivatorNodeRef}
          type="button"
          aria-label={t('payments.reorder', { name: item.name })}
          className="text-muted hover:text-foreground cursor-grab active:cursor-grabbing rounded-md focus-visible:outline-2 focus-visible:outline-brand aria-disabled:opacity-50"
          {...attributes}
          {...listeners}
        >
          <GripVertical className="h-4 w-4" />
        </button>
      </td>
      <td className="px-3 py-3 font-mono text-xs text-secondary">#{item.id}</td>
      <td className="px-3 py-3 font-medium text-foreground">
        {item.name}
        {!item.enable && <span className="block text-xs font-normal text-muted">{t('marketing.k102')}</span>}
      </td>
      <td className="px-3 py-3">
        <span className="rounded bg-brand-soft px-2 py-0.5 text-xs font-semibold text-brand">
          {driverDisplayName(item.payment)}
        </span>
      </td>
      <td className="px-3 py-3 text-xs text-secondary">
        {item.handling_fee_fixed ? formatCents(item.handling_fee_fixed) : '¥0.00'} +{' '}
        {item.handling_fee_percent ?? 0}%
      </td>
      <td className="px-3 py-3">
        <button
          type="button"
          onClick={() => onCopyUrl(item.notify_url)}
          className="inline-flex items-center gap-1.5 font-mono text-xs text-brand hover:underline cursor-pointer"
        >
          <Copy className="h-3 w-3" />
          <span>{t('payments.k001')}</span>
        </button>
      </td>
      <td className="px-3 py-3">
        <Switch aria-label={t('common.enable')} disabled={actionsDisabled} checked={item.enable} onCheckedChange={() => onToggle(item.id)} />
      </td>
      <td className="px-3 py-3 text-right">
        <div className="inline-flex items-center gap-1">
          <Button aria-label={t('common.edit')} aria-disabled={actionsDisabled} title={t('common.edit')} type="button" variant="ghost" size="icon" className="aria-disabled:opacity-50" onClick={e => onEdit(item, e.currentTarget)}>
            <Edit3 className="h-3.5 w-3.5" />
          </Button>
          <Button aria-label={t('common.delete')} disabled={actionsDisabled} title={t('common.delete')} type="button" variant="ghost" size="icon" onClick={() => onDelete(item.id)}>
            <Trash2 className="h-3.5 w-3.5 text-danger" />
          </Button>
        </div>
      </td>
    </tr>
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

  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['AdminPaymentDto'] | null>(null);
  const editorOpener = useRef<HTMLButtonElement | null>(null);
  const addButton = useRef<HTMLButtonElement | null>(null);
  const writeInProgress = useRef(false);
  const fieldId = useId();

  const [name, setName] = useState('');
  const [driver, setDriver] = useState('AlipayF2f');
  const [icon, setIcon] = useState('');
  const [notifyDomain, setNotifyDomain] = useState('');
  const [feeFixedYuan, setFeeFixedYuan] = useState('');
  const [feePercent, setFeePercent] = useState('');
  const [driverConfig, setDriverConfig] = useState<Record<string, string>>({});

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );

  const paymentsQuery = useQuery({
    queryKey: paymentsKey,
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

  const invalidate = () => queryClient.invalidateQueries({ queryKey: paymentsKey });

  const sortMutation = useAdminSort(paymentsQuery.data, {
    queryKey: paymentsKey,
    resource: 'payment',
    success: count => t('payments.k002', { count }),
    empty: t('payments.k027'),
    partial: t('payments.partialSort'),
  });
  const items = sortMutation.rows;

  const toggleMutation = useMutation({
    mutationFn: async (id: number) => {
      requirePaymentReceipt(unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/payment/show', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ));
    },
    onSettled: invalidate,
  });

  const dropMutation = useMutation({
    mutationFn: async (id: number) => {
      requirePaymentReceipt(unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/payment/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ));
    },
    onSuccess: () => toast.success(t('payments.k003')),
    onSettled: invalidate,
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
      requirePaymentReceipt(unwrapEnvelope(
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
      ));
    },
    onSuccess: async () => {
      setDrawerOpen(false);
      toast.success(t('payments.k004'));
      await invalidate();
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('common.requestFailed'));
    },
  });

  const paymentPending = sortMutation.isPending || toggleMutation.isPending || dropMutation.isPending || saveMutation.isPending;
  const actionsDisabled = paymentPending || paymentsQuery.isError;
  // Lock before dispatch so two actions in the same event turn cannot issue overlapping writes.
  const runWrite = async (action: () => Promise<unknown> | undefined) => {
    if (writeInProgress.current || actionsDisabled) return;
    writeInProgress.current = true;
    try { await action(); }
    catch { /* React Query reports mutation errors. */ }
    finally { writeInProgress.current = false; }
  };

  const openModal = (item: Schemas['AdminPaymentDto'] | null, opener: HTMLButtonElement) => {
    if (actionsDisabled || writeInProgress.current) return;
    editorOpener.current = opener;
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

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!name.trim()) return;
    void runWrite(() => saveMutation.mutateAsync());
  };

  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('payments.k005')}</h1>
          <p className="text-xs text-secondary">
            {t('payments.k026')}
          </p>
        </div>

        <Button asChild className="aria-disabled:opacity-50">
          <button ref={addButton} type="button" aria-disabled={actionsDisabled} onClick={e => openModal(null, e.currentTarget)}>
            <Plus className="h-4 w-4" />
            <span>{t('payments.k006')}</span>
          </button>
        </Button>
      </div>

      <div className="grid grid-cols-2 gap-3 sm:grid-cols-3">
        {[
          { label: t('payments.k005'), value: items.length },
          { label: t('common.enable'), value: items.filter((i) => i.enable).length },
          {
            label: t('operator.disabledChannels'),
            value: items.filter((i) => !i.enable).length,
          },
        ].map((cell) => (
          <div key={cell.label} className="rounded-xl border border-border bg-surface p-4">
            <span className="text-xs text-secondary">{cell.label}</span>
            <p className="mt-1 text-xl font-semibold tabular-nums">{cell.value}</p>
          </div>
        ))}
      </div>

      {items.length > 0 && !items.some((i) => i.enable) && (
        <p role="alert" className="rounded-xl border border-danger/40 bg-danger/10 px-4 py-3 text-xs font-medium text-danger">{t('operator.noChannel')}</p>
      )}

      {paymentsQuery.isError && <LoadError query={paymentsQuery} />}
      <div className="overflow-hidden rounded-xl border border-border bg-surface" aria-busy={paymentsQuery.isFetching}>
        <div className="overflow-x-auto">
          <DndContext
            sensors={sensors}
            collisionDetection={closestCenter}
            onDragEnd={event => void runWrite(() => sortMutation.move(event))}
          >
            <table className="w-full text-left text-sm">
              <thead>
                <tr className="border-b border-border bg-subtle/45 text-xs font-medium text-secondary">
                  <th className="px-3 py-3 w-10" />
                  <th className="px-3 py-3">ID</th>
                  <th className="px-3 py-3">{t('payments.k007')}</th>
                  <th className="px-3 py-3">{t('payments.k008')}</th>
                  <th className="px-3 py-3">{t('payments.k009')}</th>
                  <th className="px-3 py-3">{t('payments.k010')}</th>
                  <th className="px-3 py-3">{t('common.enable')}</th>
                  <th className="px-3 py-3 text-right">{t('common.actions')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border tabular-nums">
                {items.length === 0 ? (
                  !paymentsQuery.isError && !paymentsQuery.isLoading && (
                    <tr>
                      <td colSpan={8} className="px-4 py-10 text-center text-secondary">
                        {t('payments.k025')}
                      </td>
                    </tr>
                  )
                ) : (
                  <SortableContext
                    items={items.map((i) => i.id)}
                    strategy={verticalListSortingStrategy}
                  >
                    {items.map((item) => (
                      <SortablePaymentRow
                        key={item.id}
                        item={item}
                        actionsDisabled={actionsDisabled}
                        onToggle={id => void runWrite(() => toggleMutation.mutateAsync(id))}
                        onEdit={openModal}
                        onDelete={id => void runWrite(() => window.confirm(t('common.confirmDelete')) ? dropMutation.mutateAsync(id) : undefined)}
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
                  </SortableContext>
                )}
              </tbody>
            </table>
          </DndContext>
        </div>
      </div>

      <Dialog open={drawerOpen} onOpenChange={open => { if (open || !writeInProgress.current) setDrawerOpen(open); }}>
        <DrawerContent className="max-w-xl" disableOverlayDismiss onCloseAutoFocus={event => {
          event.preventDefault();
          const opener = editorOpener.current;
          (opener?.isConnected ? opener : addButton.current)?.focus();
        }}>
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
                <Label htmlFor={`${fieldId}-name`}>{t('payments.k014')}</Label>
                <Input
                  id={`${fieldId}-name`}
                  required
                  placeholder={t('payments.k015')}
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                />
              </div>

              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-driver`}>{t('payments.k016')}</Label>
                <Select id={`${fieldId}-driver`} value={driver} onChange={(e) => { setDriverConfig({}); filledKeyRef.current = null; setDriver(e.target.value); }}>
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
                <Label htmlFor={`${fieldId}-fixed`}>{t('payments.k017')}</Label>
                <Input
                  id={`${fieldId}-fixed`}
                  inputMode="decimal"
                  placeholder="0.00"
                  value={feeFixedYuan}
                  onChange={(e) => setFeeFixedYuan(e.target.value)}
                />
              </div>

              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-percent`}>{t('payments.k018')}</Label>
                <Input
                  id={`${fieldId}-percent`}
                  inputMode="decimal"
                  placeholder="2.5"
                  value={feePercent}
                  onChange={(e) => setFeePercent(e.target.value)}
                />
              </div>

              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-icon`}>{t('payments.k019')}</Label>
                <Input id={`${fieldId}-icon`} inputMode="url" value={icon} onChange={(e) => setIcon(e.target.value)} />
              </div>

              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-notify`}>{t('payments.k020')}</Label>
                <Input
                  id={`${fieldId}-notify`}
                  inputMode="url"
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
              <h3 className="text-xs font-semibold text-foreground uppercase">
                {t('payments.k023', { v0: driverDisplayName(driver) })}
              </h3>

              {formSchemaQuery.isError ? <LoadError query={formSchemaQuery} /> : formSchemaQuery.isLoading ? (
                <p className="text-xs text-secondary">{t('payments.k021')}</p>
              ) : (
                Object.entries(formSchemaQuery.data ?? {}).map(([fieldKey, meta], index) => (
                  <div key={fieldKey} className="space-y-1.5">
                    <Label htmlFor={`${fieldId}-credential-${index}`}>{meta.label || fieldKey}</Label>
                    {meta.type === 'select' && meta.options.length > 0 ? (
                      <Select
                        id={`${fieldId}-credential-${index}`}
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
                        id={`${fieldId}-credential-${index}`}
                        placeholder={meta.placeholder || fieldKey}
                        className="font-mono text-xs"
                        value={driverConfig[fieldKey] ?? ''}
                        onChange={(e) =>
                          setDriverConfig((prev) => ({ ...prev, [fieldKey]: e.target.value }))
                        }
                      />
                    )}
                    {meta.description && (
                      <p className="text-[11px] text-muted">{meta.description}</p>
                    )}
                  </div>
                ))
              )}
            </div>

            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button type="button" variant="outline" onClick={() => { if (!writeInProgress.current) setDrawerOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={actionsDisabled || !formSchemaQuery.isSuccess}>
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
