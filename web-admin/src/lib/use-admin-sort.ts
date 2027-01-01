import type { DragEndEvent } from '@dnd-kit/core';
import { arrayMove } from '@dnd-kit/sortable';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { adminPathParams, apiClient, ApiRequestError, unwrapEnvelope } from '@/api/client';
import { t } from '@/i18n';
import { useToast } from '@/providers/toast';

type Resource = 'plan' | 'payment' | 'notice' | 'knowledge' | 'server/manage';

export function useAdminSort<T extends { id: number }>(
  data: T[] | undefined,
  options: {
    resource: Resource;
    queryKey: readonly unknown[];
    success: (count: number) => string;
    empty: string;
    failure?: string;
    partial?: string;
  },
) {
  const client = useQueryClient();
  const toast = useToast();
  const { queryKey, resource } = options;
  const sort = useMutation({
    mutationFn: async ({ next }: { before: T[]; next: T[] }) => {
      const count = unwrapEnvelope(
        await apiClient.POST(`/api/v2/{secure_path}/${resource}/sort`, {
          params: { path: adminPathParams() },
          body: { ids: next.map(row => row.id) },
        }),
      );
      if (count === 0) throw new ApiRequestError(options.empty);
      if (!Number.isSafeInteger(count) || count < 0 || count > next.length) {
        throw new ApiRequestError(options.failure ?? t('common.requestFailed'));
      }
      if (options.partial && count !== next.length) throw new ApiRequestError(options.partial);
      return count;
    },
    onSuccess: (count, { before, next }) => {
      // Only commit against the snapshot we dragged. A concurrent refresh may
      // have changed the list or an unrelated field on one of its rows.
      if (client.getQueryData(queryKey) === before) client.setQueryData(queryKey, next);
      toast.success(options.success(count));
    },
    onError: err => toast.error(
      err instanceof ApiRequestError ? err.message : options.failure ?? t('common.requestFailed'),
    ),
    onSettled: () => {
      // Refresh every sort variant, including node lists ordered by a column.
      const refresh = client.invalidateQueries({ queryKey: queryKey.slice(0, 2) });
      if (options.partial) return refresh;
    },
  });

  function move({ active, over }: DragEndEvent) {
    if (!data || sort.isPending || !over || active.id === over.id) return;
    const from = data.findIndex(row => row.id === active.id);
    const to = data.findIndex(row => row.id === over.id);
    if (from < 0 || to < 0) return;
    return sort.mutateAsync({ before: data, next: arrayMove(data, from, to) }).catch(() => undefined);
  }

  // A failed save drops the preview immediately, even if refetch fails or
  // React Query shares the unchanged server response with the previous one.
  const preview = sort.isPending && sort.variables.before === data;
  return { rows: preview ? sort.variables.next : data ?? [], isPending: sort.isPending, move };
}
