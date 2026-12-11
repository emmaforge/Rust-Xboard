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
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

const routeSchema = z.object({
  remarks: z.string().trim().min(1, t('nodeRoutes.k001')),
  matchesText: z.string().trim().min(1, t('nodeRoutes.k002')),
  action: z.enum(['block', 'dns', 'direct', 'proxy']),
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
      const matches = values.matchesText
        .split('\n')
        .map((l) => l.trim())
        .filter(Boolean);
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/route/save', {
          params: { path: adminPathParams() },
          body: {
            id: editing?.id ?? null,
            remarks: values.remarks,
            match: matches,
            action: values.action,
            action_value: values.actionValue || null,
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

  const openModal = (item: Schemas['ServerRouteDto'] | null) => {
    setEditing(item);
    form.reset({
      remarks: item?.remarks ?? '',
      matchesText: item?.match.join('\n') ?? '',
      action:
        item?.action === 'dns' || item?.action === 'direct' || item?.action === 'proxy'
          ? item.action
          : 'block',
      actionValue: item?.action_value ?? '',
    });
    setDialogOpen(true);
  };

  const columns = useMemo<ColumnDef<Schemas['ServerRouteDto']>[]>(
    () => [
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => <span className="font-mono text-xs">#{row.original.id}</span>,
      },
      {
        accessorKey: 'remarks',
        header: t('nodeRoutes.k005'),
        cell: ({ row }) => <span className="font-medium">{row.original.remarks}</span>,
      },
      {
        id: 'match_count',
        header: t('nodeRoutes.k006'),
        cell: ({ row }) => <span>{t('nodeRoutes.k022', { v0: row.original.match.length })}</span>,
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
          <h1 className="text-xl font-semibold text-foreground">{t('nodeRoutes.k008')}</h1>
          <p className="text-xs text-secondary">
            {t('nodeRoutes.k021')}
          </p>
        </div>

        <Button type="button" onClick={() => openModal(null)}>
          <Plus className="h-4 w-4" />
          <span>{t('nodeRoutes.k009')}</span>
        </Button>
      </div>

      <DataTable
        columns={columns}
        data={routesQuery.data ?? []}
        isLoading={routesQuery.isLoading}
      />

      <Dialog open={dialogOpen} onOpenChange={setDialogOpen}>
        <DialogContent className="max-w-lg" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editing ? t('nodeRoutes.k010') : t('nodeRoutes.k009')}</DialogTitle>
            <DialogDescription>{t('nodeRoutes.k011')}</DialogDescription>
          </DialogHeader>

          <form
            onSubmit={form.handleSubmit((vals) => saveMutation.mutate(vals))}
            className="space-y-4"
          >
            <div className="space-y-1.5">
              <Label>{t('nodeRoutes.k012')}</Label>
              <Input placeholder={t('nodeRoutes.k013')} {...form.register('remarks')} />
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label>{t('nodeRoutes.k007')}</Label>
                <Select {...form.register('action')}>
                  <option value="block">{t('nodeRoutes.k014')}</option>
                  <option value="dns">{t('nodeRoutes.k015')}</option>
                  <option value="direct">{t('nodeRoutes.k016')}</option>
                  <option value="proxy">{t('nodeRoutes.k017')}</option>
                </Select>
              </div>

              <div className="space-y-1.5">
                <Label>{t('nodeRoutes.k018')}</Label>
                <Input placeholder="1.1.1.1" {...form.register('actionValue')} />
              </div>
            </div>

            <div className="space-y-1.5">
              <Label>{t('nodeRoutes.k019')}</Label>
              <Textarea
                rows={6}
                placeholder={'protocol:bittorrent\nregexp:.*\\.torrent$'}
                className="font-mono text-xs"
                {...form.register('matchesText')}
              />
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setDialogOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={saveMutation.isPending}>
                {t('nodeRoutes.k020')}
              </Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
