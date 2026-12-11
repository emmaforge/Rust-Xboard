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

  const openModal = (group: Schemas['ServerGroupDto'] | null) => {
    setEditing(group);
    form.reset({ name: group?.name ?? '' });
    setDialogOpen(true);
  };

  const columns = useMemo<ColumnDef<Schemas['ServerGroupDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => <span className="font-mono text-xs">#{row.original.id}</span>,
      },
      {
        accessorKey: 'name',
        header: t('nodeGroups.k005'),
        cell: ({ row }) => <span className="font-medium">{row.original.name}</span>,
      },
      {
        accessorKey: 'users_count',
        header: t('nodeGroups.k006'),
      },
      {
        accessorKey: 'server_count',
        header: t('nodeGroups.k007'),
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
            <Button
              type="button"
              variant="ghost"
              size="icon"
              onClick={() => openModal(row.original)}
            >
              <Edit3 className="h-3.5 w-3.5" />
            </Button>
            <Button
              type="button"
              variant="ghost"
              size="icon"
              onClick={() => dropMutation.mutate(row.original.id)}
            >
              <Trash2 className="h-3.5 w-3.5 text-danger" />
            </Button>
          </div>
        ),
      },
    ],
    [dropMutation],
  );

  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('nodeGroups.k009')}</h1>
          <p className="text-xs text-secondary">
            {t('nodeGroups.k015')}
          </p>
        </div>

        <Button type="button" onClick={() => openModal(null)}>
          <Plus className="h-4 w-4" />
          <span>{t('nodeGroups.k010')}</span>
        </Button>
      </div>

      <DataTable
        columns={columns}
        data={groupsQuery.data ?? []}
        isLoading={groupsQuery.isLoading}
      />

      <Dialog open={dialogOpen} onOpenChange={setDialogOpen}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('nodeGroups.k011') : t('nodeGroups.k010')}</DialogTitle>
            <DialogDescription>{t('nodeGroups.k012')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit((vals) => saveMutation.mutate(vals))}
            className="space-y-4"
          >
            <div className="space-y-1.5">
              <Label>{t('nodeGroups.k005')}</Label>
              <Input placeholder={t('nodeGroups.k013')} {...form.register('name')} />
              {form.formState.errors.name && (
                <p className="text-xs text-danger">{form.formState.errors.name.message}</p>
              )}
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setDialogOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={saveMutation.isPending}>
                {t('nodeGroups.k014')}
              </Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
