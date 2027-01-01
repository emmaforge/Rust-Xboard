import { Button } from '@/components/ui/button';
import { useT } from '@/i18n';

export function LoadError({ query, compact = false }: {
  query: { isFetching: boolean; refetch: () => Promise<unknown> };
  compact?: boolean;
}) {
  const t = useT();
  return (
    <div role="alert" className={compact ? 'flex flex-col items-start gap-2 text-xs text-danger' : 'flex items-center justify-between gap-3 text-danger'}>
      {t('common.loadFailed')}
      <Button type="button" variant="outline" size={compact ? 'sm' : undefined} disabled={query.isFetching} onClick={() => void query.refetch()}>
        {t('login.k027')}
      </Button>
    </div>
  );
}
