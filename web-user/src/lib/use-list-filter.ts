import { useMemo, useState } from 'react';
import { useI18n } from '@/providers/i18n';

// Keep "All" distinct from any label supplied by the server, including an empty string.
export function useListFilter(labels: string[]) {
  const { t } = useI18n();
  const [choice, onChange] = useState('');
  const options = useMemo(() => [
    { value: '', label: t('common.all') },
    ...Array.from(new Set(labels), label => ({ value: '/' + label, label })),
  ], [labels, t]);
  const value = options.some(option => option.value === choice) ? choice : '';
  return {
    selected: value ? value.slice(1) : null,
    control: labels.length ? { options, value, onChange } : null,
  };
}
