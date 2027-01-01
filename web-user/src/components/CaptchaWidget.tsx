import { forwardRef } from 'react';
import { useI18n } from '@/providers/i18n';
import {
  CaptchaWidget as Widget,
  type CaptchaWidgetHandle,
  type CaptchaWidgetProps,
} from '../../../web-shared/CaptchaWidget';

export type { CaptchaWidgetHandle };

export const CaptchaWidget = forwardRef<CaptchaWidgetHandle, CaptchaWidgetProps>(
  function CaptchaWidget({ config, v3Action = 'register' }, ref) {
    const { t } = useI18n();
    return (
      <Widget ref={ref} config={config} v3Action={v3Action} theme={document.documentElement.classList.contains('dark') ? 'dark' : 'light'}
        labels={{
          missing: t('auth.captchaNotConfigured'),
          loading: t('auth.captchaLoading'),
          script: t('auth.captchaLoadFailed'),
          render: t('auth.captchaRenderFailed'),
          noglobal: t('auth.captchaGlobalMissing'),
          retry: t('auth.captchaRetry'),
        }}
      />
    );
  },
);
