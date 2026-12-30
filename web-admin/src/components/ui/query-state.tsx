import { Button } from '@/components/ui/button';
import { t } from '@/i18n';

/** Shared error state: a failed query must never masquerade as empty/0. */
export function QueryError({ onRetry }: { onRetry?: () => void }) {
  return (
    <div className="rounded-[1.25rem] border border-border bg-surface p-6 text-sm text-secondary" role="alert">
      <p>{t('common.loadFailed')}</p>
      {onRetry && (
        <Button type="button" variant="outline" size="sm" className="mt-3" onClick={onRetry}>
          {t('common.refresh')}
        </Button>
      )}
    </div>
  );
}
