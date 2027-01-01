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
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { useWriteLock } from '@/lib/use-write-lock';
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
  const fieldId = useId();
  const editorOpener = useRef<HTMLButtonElement | null>(null);
  const addButton = useRef<HTMLButtonElement | null>(null);
  const { writing, runWrite } = useWriteLock();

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

  const actionPending = saveMutation.isPending || dropMutation.isPending;
  const openModal = useCallback((group: Schemas['ServerGroupDto'] | null, opener: HTMLButtonElement) => {
    if (writing.current) return;
    editorOpener.current = opener;
    setEditing(group);
    form.reset({ name: group?.name ?? '' });
    setDialogOpen(true);
  }, [form]);

  const columns = useMemo<ColumnDef<Schemas['ServerGroupDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => (
          <span className="font-mono text-xs">#{row.original.id}</span>
        ),
      },
      {
        accessorKey: 'name',
        header: t('nodeGroups.k005'),
        cell: ({ row }) => (
          <span className="font-medium">{row.original.name}</span>
        ),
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
          <h1 className="text-xl font-semibold text-foreground">{t('nodeGroups.k009')}</h1>
          <p className="text-xs text-secondary">
            {t('nodeGroups.k015')}
          </p>
        </div>

        <Button asChild>
          <button ref={addButton} type="button" disabled={actionPending} onClick={event => openModal(null, event.currentTarget)}>
            <Plus className="h-4 w-4" />
            <span>{t('nodeGroups.k010')}</span>
          </button>
        </Button>
      </div>

      {groupsQuery.isError && <LoadError query={groupsQuery} />}
      <DataTable
        columns={columns}
        data={groupsQuery.data ?? []}
        isLoading={groupsQuery.isLoading}
        getRowId={group => String(group.id)}
      />

      <Dialog open={dialogOpen} onOpenChange={open => { if (open || !writing.current) setDialogOpen(open); }}>
        <DialogContent className="max-w-md" disableOverlayDismiss onCloseAutoFocus={event => {
          event.preventDefault();
          const opener = editorOpener.current;
          (opener?.isConnected ? opener : addButton.current)?.focus();
        }}>
          <DialogHeader>
            <DialogTitle>{editing ? t('nodeGroups.k011') : t('nodeGroups.k010')}</DialogTitle>
            <DialogDescription>{t('nodeGroups.k012')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit(values => runWrite(() => saveMutation.mutateAsync(values)))}
            className="space-y-4"
          >
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveMutation.isPending} className="space-y-4 min-w-0">
            <div className="space-y-1.5">
              <Label htmlFor={fieldId}>{t('nodeGroups.k005')}</Label>
              <Input id={fieldId} placeholder={t('nodeGroups.k013')} {...form.register('name')}
                aria-invalid={!!form.formState.errors.name}
                aria-describedby={form.formState.errors.name ? `${fieldId}-error` : undefined} />
              {form.formState.errors.name && (
                <p id={`${fieldId}-error`} className="text-xs text-danger">{form.formState.errors.name.message}</p>
              )}
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" disabled={saveMutation.isPending} onClick={() => { if (!writing.current) setDialogOpen(false); }}>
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
