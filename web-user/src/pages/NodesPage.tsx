import { useQuery } from '@tanstack/react-query';
import { RefreshCw, Search } from 'lucide-react';
import { useMemo, useState } from 'react';
import { apiClient, unwrapRaw } from '@/api/client';
import { Button } from '@/components/ui/button';
import { SegmentedControl } from '@/components/ui/controls';
import { Input } from '@/components/ui/input';
import { formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { pollingInterval } from '@/lib/polling';
import { useI18n } from '@/providers/i18n';
import { QueryError } from '@/components/ui/query-state';

export function NodesPage() {
  const { t } = useI18n();
  const [protocolFilter, setProtocolFilter] = useState<string>('__ALL__');
  const [keyword, setKeyword] = useState('');

  const nodesQuery = useQuery({
    queryKey: ['user', 'nodes'],
    queryFn: async () => unwrapRaw(await apiClient.GET('/api/v1/user/server/fetch')),
    refetchInterval: pollingInterval(30_000),
  });

  const nodes = nodesQuery.data?.data ?? [];

  const protocolOptions = useMemo(() => {
    const set = new Set<string>();
    for (const node of nodes) {
      if (node.type) set.add(node.type.toUpperCase());
    }
    const sorted = Array.from(set).sort();
    if (sorted.length === 0) return [];
    return [
      { value: '__ALL__', label: t('common.all') },
      ...sorted.map((proto) => ({ value: proto, label: proto })),
    ];
  }, [nodes, t]);

  const filteredNodes = useMemo(() => {
    const kw = keyword.trim().toLowerCase();
    return nodes.filter((node) => {
      if (
        protocolFilter !== '__ALL__' &&
        protocolOptions.some((o) => o.value === protocolFilter) &&
        (node.type ?? '').toUpperCase() !== protocolFilter
      ) {
        return false;
      }
      if (!kw) return true;
      return (
        (node.name ?? '').toLowerCase().includes(kw) ||
        (node.tags ?? []).some((tag) => (tag ?? '').toLowerCase().includes(kw))
      );
    });
  }, [keyword, nodes, protocolFilter, protocolOptions]);

  const onlineCount = useMemo(
    () => nodes.filter((n) => n.is_online === 1).length,
    [nodes],
  );

  return (
    <div className="space-y-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('node.title')}</h1>
          <p className="mt-1 text-sm text-secondary">{t('node.subtitle')}</p>
        </div>

        <div className="flex items-center gap-3">
          <span className="text-xs font-medium text-secondary tabular-nums">
            {t('node.online')}: <strong className="text-foreground">{onlineCount}</strong> / {nodes.length}
          </span>
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={nodesQuery.isFetching}
            onClick={() => void nodesQuery.refetch()}
          >
            <RefreshCw className={cn('h-3.5 w-3.5', nodesQuery.isFetching && 'animate-spin')} />
            <span>{t('common.refresh')}</span>
          </Button>
        </div>
      </div>

      {/* Filters */}
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        {protocolOptions.length > 0 ? (
          <SegmentedControl
            options={protocolOptions}
            value={protocolFilter}
            onChange={setProtocolFilter}
          />
        ) : (
          <div />
        )}

        <div className="relative w-full sm:w-68">
          <Search className="pointer-events-none absolute top-1/2 start-3.5 h-4 w-4 -translate-y-1/2 text-muted" />
          <Input
            value={keyword}
            onChange={(e) => setKeyword(e.target.value)}
            placeholder={t('common.search')}
            aria-label={t('common.search')}
            className="ps-9.5"
          />
        </div>
      </div>

      {nodesQuery.isError && !nodesQuery.data ? (
        <QueryError onRetry={() => void nodesQuery.refetch()} />
      ) : nodesQuery.isLoading ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : filteredNodes.length === 0 ? (
        <div className="xb-surface rounded-2xl p-10 text-center text-sm text-secondary">
          {t('common.empty')}
        </div>
      ) : (
        <div className="xb-surface overflow-hidden rounded-2xl">
          <div className="overflow-x-auto">
            <table className="w-full text-start text-sm">
              <thead>
                <tr className="border-b border-border bg-subtle/45 text-xs font-medium text-secondary">
                  <th className="px-5 py-3.5">{t('common.status')}</th>
                  <th className="px-5 py-3.5">{t('node.name')}</th>
                  <th className="px-5 py-3.5">{t('node.protocol')}</th>
                  <th className="px-5 py-3.5">{t('dash.rate')}</th>
                  <th className="px-5 py-3.5">{t('node.tags')}</th>
                  <th className="px-5 py-3.5 text-end">{t('node.lastCheck')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border/75 tabular-nums">
                {filteredNodes.map((node) => {
                  const online = node.is_online === 1;
                  return (
                    <tr
                      key={`${node.type ?? 'node'}-${node.id}`}
                      className="hover:bg-subtle/35 transition-colors duration-150"
                    >
                      <td className="px-5 py-3.5 whitespace-nowrap">
                        <span className="inline-flex items-center gap-2 text-xs font-medium">
                          <span
                            className={cn(
                              'h-2 w-2 rounded-full',
                              online ? 'bg-success' : 'bg-warning',
                            )}
                          />
                          <span className={online ? 'text-success' : 'text-warning'}>
                            {online ? t('node.online') : t('node.offline')}
                          </span>
                        </span>
                      </td>
                      <td className="px-5 py-3.5 font-semibold text-foreground">{node.name}</td>
                      <td className="px-5 py-3.5">
                        <span className="inline-flex rounded-lg bg-brand-soft px-2.5 py-0.5 text-xs font-semibold text-brand">
                          {(node.type ?? '—').toUpperCase()}
                        </span>
                      </td>
                      <td className="px-5 py-3.5 font-medium text-foreground">
                        {String(node.rate)}x
                      </td>
                      <td className="px-5 py-3.5 text-xs text-secondary">
                        {(node.tags ?? []).length > 0 ? (node.tags ?? []).join(' · ') : '—'}
                      </td>
                      <td className="px-5 py-3.5 text-end text-xs text-secondary whitespace-nowrap">
                        {formatDateTime(node.last_check_at)}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        </div>
      )}
    </div>
  );
}
