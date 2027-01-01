import { forwardRef } from 'react';
import { useT } from '@/i18n';
import {
  CaptchaWidget as Widget,
  type CaptchaWidgetHandle,
  type CaptchaWidgetProps,
} from '../../../web-shared/CaptchaWidget';

export type { CaptchaWidgetHandle };

export const CaptchaWidget = forwardRef<CaptchaWidgetHandle, CaptchaWidgetProps>(
  function CaptchaWidget({ config, v3Action = 'login' }, ref) {
    const t = useT();
    return (
      <Widget ref={ref} config={config} v3Action={v3Action} theme={'light'}
        labels={{
          missing: t('login.k028'),
          loading: t('login.k023'),
          script: t('login.k024'),
          render: t('login.k025'),
          noglobal: t('login.k026'),
          retry: t('login.k027'),
        }}
      />
    );
  },
);
