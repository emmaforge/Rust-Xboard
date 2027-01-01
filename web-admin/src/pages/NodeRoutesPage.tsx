import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Edit3, Plus, Trash2 } from 'lucide-react';
import { useCallback, useId, useMemo, useRef, useState } from 'react';
import { useForm } from 'react-hook-form';
import { z } from 'zod';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { LoadError } from '@/components/LoadError';
import { Button } from '@/components/ui/button';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { useWriteLock } from '@/lib/use-write-lock';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

const routeSchema = z.object({
  remarks: z.string().trim().min(1, t('nodeRoutes.k001')),
  // Round-25 (`round25_route_match_preserve`): no zod
  // trim -- it broke the untouched comparison for
  // spaced/empty stored elements and duplicated them.
  matchesText: z.string(),
  // Round-21 C21-P2-1 (`round21_stock_enum_preserve`): a stored
  // action outside the supported list echoes verbatim (extra
  // option below) instead of silently becoming block.
  action: z.string().trim().min(1),
  actionValue: z.string().trim(),
});

type RouteFormValues = z.infer<typeof routeSchema>;

export function NodeRoutesPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [dialogOpen, setDialogOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['ServerRouteDto'] | null>(null);
  const fieldId = useId();
  const editorOpener = useRef<HTMLButtonElement | null>(null);
  const addButton = useRef<HTMLButtonElement | null>(null);
  const { writing, runWrite } = useWriteLock();

  const form = useForm<RouteFormValues>({
    resolver: zodResolver(routeSchema),
    defaultValues: {
      remarks: '',
      matchesText: '',
      action: 'block',
      actionValue: '',
    },
  });

  const watchedAction = form.watch('action');
  const routesQuery = useQuery({
    queryKey: ['admin', 'server-routes'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/route/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const saveMutation = useMutation({
    mutationFn: async (values: RouteFormValues) => {
      // Round-24 form3: untouched match list carries back
      // verbatim (newline/spaced/empty elements); dirty
      // elements survive an edit of adjacent lines.
      const matches =
        editing && values.matchesText === editing.match.join('\n')
          ? editing.match
          : [
              ...values.matchesText
                .split('\n')
                .map((l) => l.trim())
                .filter(Boolean),
              ...(editing?.match.filter(
                (m) => m !== m.trim() || m.includes('\n') || m === '',
              ) ?? []),
            ];
      // Round-26 C26-P2-1 form5: stored empty match list
      // carried untouched must not block a rename (the
      // empty list is the stored state, not a new edit).
      if (
        matches.length === 0 &&
        !(editing && editing.match.length === 0)
      ) {
        throw new ApiRequestError(t('nodeRoutes.k002'));
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/route/save', {
          params: { path: adminPathParams() },
          body: {
            id: editing?.id ?? null,
            remarks:
              editing && values.remarks === editing.remarks.trim()
                ? editing.remarks
                : values.remarks,
            match: matches,
            action: values.action,
            action_value:
              editing &&
              values.actionValue === (editing.action_value ?? '').trim()
                ? editing.action_value
                : values.actionValue || null,
          },
        }),
      );
    },
    onSuccess: () => {
      setDialogOpen(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'server-routes'] });
      toast.success(t('nodeRoutes.k003'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    },
  });

  const dropMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/route/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'server-routes'] });
      toast.success(t('nodeRoutes.k004'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('plans.k008'));
    },
  });

  const actionPending = saveMutation.isPending || dropMutation.isPending;
  const openModal = useCallback((item: Schemas['ServerRouteDto'] | null, opener: HTMLButtonElement) => {
    if (writing.current) return;
    editorOpener.current = opener;
    setEditing(item);
    form.reset({
      remarks: item?.remarks ?? '',
      matchesText: item?.match.join('\n') ?? '',
      action: item?.action ?? 'block',
      actionValue: item?.action_value ?? '',
    });
    setDialogOpen(true);
  }, [form]);

  const columns = useMemo<ColumnDef<Schemas['ServerRouteDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => (
          <span className="font-mono text-xs">#{row.original.id}</span>
        ),
      },
      {
        accessorKey: 'remarks',
        header: t('nodeRoutes.k005'),
        cell: ({ row }) => (
          <span className="font-medium">{row.original.remarks}</span>
        ),
      },
      {
        id: 'match_count',
        header: t('nodeRoutes.k006'),
        cell: ({ row }) => (
<span>{t('nodeRoutes.k022', { v0: row.original.match.length })}</span>
        ),
      },
      {
        accessorKey: 'action',
        header: t('nodeRoutes.k007'),
        cell: ({ row }) => (
          <span className="rounded bg-brand-soft px-2 py-0.5 text-xs font-medium text-brand">
            {row.original.action.toUpperCase()}
            {row.original.action_value ? ` (${row.original.action_value})` : ''}
          </span>
        ),
      },
      {
        accessorKey: 'updated_at',
        header: t('nodeGroups.k008'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.updated_at)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        enableSorting: false,
        cell: ({ row }) => (
          <div className="inline-flex items-center gap-1">
            <Button aria-label={t('common.edit')} title={t('common.edit')}
              type="button"
              variant="ghost"
              size="icon"
              disabled={actionPending}
              onClick={event => openModal(row.original, event.currentTarget)}
            >
              <Edit3 className="h-3.5 w-3.5" />
            </Button>
            <Button aria-label={t('common.delete')} title={t('common.delete')}
              type="button"
              variant="ghost"
              size="icon"
              disabled={actionPending}
              onClick={() => void runWrite(() => window.confirm(t('common.confirmDelete'))
                ? dropMutation.mutateAsync(row.original.id) : undefined)}
            >
              <Trash2 className="h-3.5 w-3.5 text-danger" />
            </Button>
          </div>
        ),
      },
    ],
    [dropMutation.mutateAsync, actionPending, openModal, runWrite],
  );

  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('nodeRoutes.k008')}</h1>
          <p className="text-xs text-secondary">
            {t('nodeRoutes.k021')}
          </p>
        </div>

        <Button asChild>
          <button ref={addButton} type="button" disabled={actionPending} onClick={event => openModal(null, event.currentTarget)}>
            <Plus className="h-4 w-4" />
            <span>{t('nodeRoutes.k009')}</span>
          </button>
        </Button>
      </div>

      {routesQuery.isError && <LoadError query={routesQuery} />}
      <DataTable
        columns={columns}
        data={routesQuery.data ?? []}
        isLoading={routesQuery.isLoading}
        getRowId={route => String(route.id)}
      />

      <Dialog open={dialogOpen} onOpenChange={open => { if (open || !writing.current) setDialogOpen(open); }}>
        <DialogContent className="max-w-lg" disableOverlayDismiss onCloseAutoFocus={event => {
          event.preventDefault();
          const opener = editorOpener.current;
          (opener?.isConnected ? opener : addButton.current)?.focus();
        }}>
          <DialogHeader>
            <DialogTitle>{editing ? t('nodeRoutes.k010') : t('nodeRoutes.k009')}</DialogTitle>
            <DialogDescription>{t('nodeRoutes.k011')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit(values => runWrite(() => saveMutation.mutateAsync(values)))}
            className="space-y-4"
          >
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveMutation.isPending} className="space-y-4 min-w-0">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-remarks`}>{t('nodeRoutes.k012')}</Label>
              <Input id={`${fieldId}-remarks`} placeholder={t('nodeRoutes.k013')} {...form.register('remarks')}
                aria-invalid={!!form.formState.errors.remarks}
                aria-describedby={form.formState.errors.remarks ? `${fieldId}-remarks-error` : undefined} />
              {form.formState.errors.remarks && (
                <p id={`${fieldId}-remarks-error`} className="text-xs text-danger">{form.formState.errors.remarks.message}</p>
              )}
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-action`}>{t('nodeRoutes.k007')}</Label>
                <Select id={`${fieldId}-action`} {...form.register('action')}>
                  {!['block', 'dns', 'direct', 'proxy'].includes(watchedAction) && (
                    <option value={watchedAction}>
                      {t('nodeRoutes.k023', { v0: watchedAction })}
                    </option>
                  )}
                  <option value="block">{t('nodeRoutes.k014')}</option>
                  <option value="dns">{t('nodeRoutes.k015')}</option>
                  <option value="direct">{t('nodeRoutes.k016')}</option>
                  <option value="proxy">{t('nodeRoutes.k017')}</option>
                </Select>
              </div>

              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-value`}>{t('nodeRoutes.k018')}</Label>
                <Input id={`${fieldId}-value`} placeholder="1.1.1.1" {...form.register('actionValue')} />
              </div>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-matches`}>{t('nodeRoutes.k019')}</Label>
              <Textarea
                id={`${fieldId}-matches`}
                rows={6}
                placeholder={'protocol:bittorrent\nregexp:.*\\.torrent$'}
                className="font-mono text-xs"
                {...form.register('matchesText')}
              />
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" disabled={saveMutation.isPending} onClick={() => { if (!writing.current) setDialogOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={actionPending}>
                {t('nodeRoutes.k020')}
              </Button>
            </div>
            </fieldset>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
