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
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

const groupSchema = z.object({
  name: z.string().trim().min(1, t('nodeGroups.k001')),
});

type GroupFormValues = z.infer<typeof groupSchema>;

export function NodeGroupsPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [dialogOpen, setDialogOpen] = useState(false);
  const [editing, setEditing] = useState<Schemas['ServerGroupDto'] | null>(null);

  const form = useForm<GroupFormValues>({
    resolver: zodResolver(groupSchema),
    defaultValues: { name: '' },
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

  const saveMutation = useMutation({
    mutationFn: async (values: GroupFormValues) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/group/save', {
          params: { path: adminPathParams() },
          body: {
            id: editing?.id ?? null,
            name: values.name,
          },
        }),
      ),
    onSuccess: () => {
      setDialogOpen(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'server-groups'] });
      toast.success(t('nodeGroups.k002'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    },
  });

  const dropMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/group/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'server-groups'] });
      toast.success(t('nodeGroups.k004'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('plans.k008'));
    },
  });

  // Round-14 C14-P2-6: save/drop share one mutex.
  const actionMutex = useActionMutex();
  const actionPending = useMutexPendingList(actionMutex, 'node-groups', [
    saveMutation.isPending,
    dropMutation.isPending,
  ]);

  const openModal = (group: Schemas['ServerGroupDto'] | null) => {
    if (actionPending) return;
    setEditing(group);
    form.reset({ name: group?.name ?? '' });
    setDialogOpen(true);
  };

  const columns = useMemo<ColumnDef<Schemas['ServerGroupDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => (
          <span className="font-mono text-sm font-semibold text-secondary">#{row.original.id}</span>
        ),
      },
      {
        accessorKey: 'name',
        header: t('nodeGroups.k005'),
        cell: ({ row }) => (
          <span className="text-[15px] font-semibold text-foreground">{row.original.name}</span>
        ),
      },
      {
        accessorKey: 'users_count',
        header: t('nodeGroups.k006'),
        cell: ({ row }) => (
          <span className="font-display text-xl font-[750] text-foreground tabular-nums">
            {row.original.users_count}
          </span>
        ),
      },
      {
        accessorKey: 'server_count',
        header: t('nodeGroups.k007'),
        cell: ({ row }) => (
          <span className="font-display text-xl font-[750] text-brand tabular-nums">
            {row.original.server_count}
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

  // Derived display values for the ledger rail (loaded data only).
  const groups = groupsQuery.data ?? [];
  const totalGroupUsers = groups.reduce((sum, g) => sum + g.users_count, 0);
  const totalGroupNodes = groups.reduce((sum, g) => sum + g.server_count, 0);
  const largestGroup = groups.reduce<(typeof groups)[number] | null>(
    (best, g) => (best === null || g.server_count > best.server_count ? g : best),
    null,
  );

  return (
    <div className="space-y-6">
      <PageHero
        title={t('nodeGroups.k009')}
        description={t('nodeGroups.k015')}
        actions={
          <Button type="button" disabled={actionPending} onClick={() => openModal(null)}>
            <Plus className="h-4 w-4" />
            <span>{t('nodeGroups.k010')}</span>
          </Button>
        }
      />

      {/* Two-pane ledger: ink summary rail + group table */}
      <div className="grid items-start gap-6 xl:grid-cols-[340px_minmax(0,1fr)]">
        <aside className="xb-soft-panel overflow-hidden rounded-[1.25rem]">
          <div className="p-6 sm:p-7">
            <div className="mb-5 h-1 w-12 rounded-full bg-brand" aria-hidden="true" />
            <p className="text-sm font-semibold opacity-70">{t('nodeGroups.k009')}</p>
            <p className="mt-2 font-display text-[3rem] leading-none sm:text-[3.5rem] font-[750] tracking-[-0.03em] tabular-nums">
              {groups.length}
            </p>
            <dl className="mt-7 space-y-0">
              <div className="flex items-baseline justify-between gap-4 border-t border-white/15 py-4">
                <dt className="text-sm font-medium opacity-70">{t('nodeGroups.k006')}</dt>
                <dd className="font-display text-2xl font-[750] tabular-nums">{totalGroupUsers}</dd>
              </div>
              <div className="flex items-baseline justify-between gap-4 border-t border-white/15 py-4">
                <dt className="text-sm font-medium opacity-70">{t('nodeGroups.k007')}</dt>
                <dd className="font-display text-2xl font-[750] tabular-nums">{totalGroupNodes}</dd>
              </div>
            </dl>
            {largestGroup ? (
              <div className="mt-2 rounded-2xl bg-white/5 p-5">
                <p className="text-sm font-semibold opacity-70">{t('nodeGroups.k007')}</p>
                <p className="mt-2 text-lg leading-snug font-bold break-words">
                  {largestGroup.name}
                </p>
                <p className="mt-2 text-sm opacity-75 tabular-nums">
                  {t('nodeGroups.k006')} {largestGroup.users_count} · {t('nodeGroups.k007')}{' '}
                  {largestGroup.server_count}
                </p>
              </div>
            ) : (
              <p className="mt-2 text-[15px] font-medium opacity-75">{t('common.noRecords')}</p>
            )}
          </div>
        </aside>

        <DataTable columns={columns} data={groups} isLoading={groupsQuery.isLoading} />
      </div>

      <Dialog open={dialogOpen} onOpenChange={(o) => { if (!o && saveMutation.isPending) return; setDialogOpen(o); }}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('nodeGroups.k011') : t('nodeGroups.k010')}</DialogTitle>
            <DialogDescription>{t('nodeGroups.k012')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit((vals) => { if (!actionPending) saveMutation.mutate(vals); })}
            className="space-y-4"
          >
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveMutation.isPending} className="space-y-4 min-w-0">
            <div className="space-y-2">
              <Label>{t('nodeGroups.k005')}</Label>
              <Input placeholder={t('nodeGroups.k013')} {...form.register('name')} />
              {form.formState.errors.name && (
                <p className="text-sm font-medium text-danger">{form.formState.errors.name.message}</p>
              )}
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" disabled={saveMutation.isPending} onClick={() => { if (!saveMutation.isPending) setDialogOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={actionPending}>
                {t('nodeGroups.k014')}
              </Button>
            </div>
            </fieldset>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
