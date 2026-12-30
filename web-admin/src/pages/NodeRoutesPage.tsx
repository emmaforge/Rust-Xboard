import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Edit3, Plus, Trash2 } from 'lucide-react';
import { useMemo, useState } from 'react';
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
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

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

  // Round-14 C14-P2-6: save/drop share one mutex.
  const actionMutex = useActionMutex();
  const actionPending = useMutexPendingList(actionMutex, 'node-routes', [
    saveMutation.isPending,
    dropMutation.isPending,
  ]);

  const openModal = (item: Schemas['ServerRouteDto'] | null) => {
    if (actionPending) return;
    setEditing(item);
    form.reset({
      remarks: item?.remarks ?? '',
      matchesText: item?.match.join('\n') ?? '',
      action: item?.action ?? 'block',
      actionValue: item?.action_value ?? '',
    });
    setDialogOpen(true);
  };

  const columns = useMemo<ColumnDef<Schemas['ServerRouteDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => (
          <span className="font-mono text-sm font-semibold text-secondary">#{row.original.id}</span>
        ),
      },
      {
        accessorKey: 'remarks',
        header: t('nodeRoutes.k005'),
        cell: ({ row }) => (
          <span className="text-[15px] font-semibold text-foreground">{row.original.remarks}</span>
        ),
      },
      {
        id: 'match_count',
        header: t('nodeRoutes.k006'),
        cell: ({ row }) => (
          <span className="font-display text-xl font-[750] text-foreground tabular-nums">
            {t('nodeRoutes.k022', { v0: row.original.match.length })}
          </span>
        ),
      },
      {
        accessorKey: 'action',
        header: t('nodeRoutes.k007'),
        cell: ({ row }) => (
          <span className="inline-flex min-h-8 items-center rounded-full bg-brand-soft px-3 py-1 text-[13px] font-bold tracking-wide text-brand">
            {row.original.action.toUpperCase()}
            {row.original.action_value ? ` (${row.original.action_value})` : ''}
          </span>
        ),
      },
      {
        accessorKey: 'updated_at',
        header: t('nodeGroups.k008'),
        cell: ({ row }) => (
          <span className="text-sm font-medium text-secondary tabular-nums">
            {formatDateTime(row.original.updated_at)}
          </span>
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
              className="h-11 w-11"
              onClick={() => openModal(row.original)}
            >
              <Edit3 className="h-5 w-5" />
            </Button>
            <Button aria-label={t('common.delete')} title={t('common.delete')}
              type="button"
              variant="ghost"
              size="icon"
              className="h-11 w-11"
              onClick={() => { if (!actionPending && window.confirm(t('common.confirmDelete'))) dropMutation.mutate(row.original.id); }}
            >
              <Trash2 className="h-5 w-5 text-danger" />
            </Button>
          </div>
        ),
      },
    ],
    [dropMutation, actionPending],
  );

  // Derived display values for the action rail (loaded data only).
  const routes = routesQuery.data ?? [];
  const totalMatches = routes.reduce((sum, r) => sum + r.match.length, 0);
  const actionClusters = (
    [
      { action: 'block', label: t('nodeRoutes.k014') },
      { action: 'dns', label: t('nodeRoutes.k015') },
      { action: 'direct', label: t('nodeRoutes.k016') },
      { action: 'proxy', label: t('nodeRoutes.k017') },
    ] as const
  ).map((cluster) => ({
    ...cluster,
    count: routes.filter((r) => r.action === cluster.action).length,
    matches: routes
      .filter((r) => r.action === cluster.action)
      .reduce((sum, r) => sum + r.match.length, 0),
  }));

  return (
    <div className="space-y-6">
      <PageHero
        title={t('nodeRoutes.k008')}
        description={t('nodeRoutes.k021')}
        actions={
          <Button type="button" disabled={actionPending} onClick={() => openModal(null)}>
            <Plus className="h-4 w-4" />
            <span>{t('nodeRoutes.k009')}</span>
          </Button>
        }
      />

      {/* Two-pane ledger: action clusters rail + rule table */}
      <div className="grid items-start gap-6 xl:grid-cols-[340px_minmax(0,1fr)]">
        <aside className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
          <div className="p-6 sm:p-7">
            <div className="mb-5 h-1 w-12 rounded-full bg-brand" aria-hidden="true" />
            <p className="text-sm font-semibold text-secondary">{t('nodeRoutes.k008')}</p>
            <div className="mt-2 flex flex-wrap items-baseline gap-x-4 gap-y-1">
              <span className="font-display text-[3.5rem] leading-none font-[750] tracking-[-0.03em] text-foreground tabular-nums">
                {routes.length}
              </span>
              <span className="text-[15px] font-semibold text-brand tabular-nums">
                {t('nodeRoutes.k006')} {totalMatches}
              </span>
            </div>
          </div>
          <div className="border-t border-border">
            {actionClusters.map((cluster) => (
              <div
                key={cluster.action}
                className="flex items-center justify-between gap-4 border-b border-border px-6 py-4 last:border-b-0 sm:px-7"
              >
                <div className="min-w-0">
                  <p className="truncate text-[15px] font-semibold text-foreground">
                    {cluster.label}
                  </p>
                  <p className="mt-0.5 text-sm font-medium text-secondary tabular-nums">
                    {t('nodeRoutes.k006')} {cluster.matches}
                  </p>
                </div>
                <span
                  className={
                    cluster.count > 0
                      ? 'font-display text-3xl font-[750] text-brand tabular-nums'
                      : 'font-display text-3xl font-[750] text-secondary tabular-nums'
                  }
                >
                  {cluster.count}
                </span>
              </div>
            ))}
          </div>
        </aside>

        <DataTable columns={columns} data={routes} isLoading={routesQuery.isLoading} />
      </div>

      <Dialog open={dialogOpen} onOpenChange={(o) => { if (!o && saveMutation.isPending) return; setDialogOpen(o); }}>
        <DialogContent className="max-w-lg" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('nodeRoutes.k010') : t('nodeRoutes.k009')}</DialogTitle>
            <DialogDescription>{t('nodeRoutes.k011')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit((vals) => { if (!actionPending) saveMutation.mutate(vals); })}
            className="space-y-4"
          >
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveMutation.isPending} className="space-y-4 min-w-0">
            <div className="space-y-2">
              <Label>{t('nodeRoutes.k012')}</Label>
              <Input placeholder={t('nodeRoutes.k013')} {...form.register('remarks')} />
            </div>

            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-2">
                <Label>{t('nodeRoutes.k007')}</Label>
                <Select {...form.register('action')}>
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

              <div className="space-y-2">
                <Label>{t('nodeRoutes.k018')}</Label>
                <Input placeholder="1.1.1.1" {...form.register('actionValue')} />
              </div>
            </div>

            <div className="space-y-2">
              <Label>{t('nodeRoutes.k019')}</Label>
              <Textarea
                rows={6}
                placeholder={'protocol:bittorrent\nregexp:.*\\.torrent$'}
                className="min-h-44 font-mono text-sm leading-relaxed"
                {...form.register('matchesText')}
              />
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" disabled={saveMutation.isPending} onClick={() => { if (!saveMutation.isPending) setDialogOpen(false); }}>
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
