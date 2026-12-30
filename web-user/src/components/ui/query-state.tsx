import { Button } from '@/components/ui/button';
import { useI18n } from '@/providers/i18n';

/** Shared error state: a failed query must never masquerade as empty/0. */
export function QueryError({ onRetry }: { onRetry?: () => void }) {
  const { t } = useI18n();
  return (
    <div className="xb-surface rounded-2xl p-8 text-sm text-secondary" role="alert">
      <p>{t('common.loadFailed')}</p>
      {onRetry && (
        <Button type="button" variant="outline" size="sm" className="mt-3" onClick={onRetry}>
          {t('common.retry')}
        </Button>
      )}
    </div>
  );
}
