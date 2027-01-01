import { useQuery } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { apiClient, unwrapEnvelope } from '@/api/client';
import { useI18n } from '@/providers/i18n';
import { LoginShell } from './LoginShell';

export function useGuestConfig() {
  return useQuery({
    queryKey: ['guest', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 30_000,
  });
}

type GuestConfig = ReturnType<typeof useGuestConfig>;

export function AuthShell({ config, children }: { config: GuestConfig; children: ReactNode }) {
  const { data, isLoading } = config;
  // A failed background refresh keeps the last successful data for display.
  // The pages still block form submission while the query is in error.
  return (
    <LoginShell
      description={data?.app_description}
      logo={data?.logo}
      appName={data?.app_name}
      background={data?.frontend_background_url}
      backgroundMobile={data?.frontend_background_url_mobile}
      loading={isLoading}
      configReady={data != null}
    >
      {children}
    </LoginShell>
  );
}

export function ConfigError({ config }: { config: GuestConfig }) {
  const { t } = useI18n();
  if (!config.isError) return null;
  return (
    <div className="mb-6 space-y-1.5">
      <p className="text-sm text-danger">{t('auth.configLoadFailed')}</p>
      <button
        type="button"
        className="text-sm font-medium text-brand hover:underline"
        onClick={() => void config.refetch()}
      >
        {t('auth.captchaRetry')}
      </button>
    </div>
  );
}
