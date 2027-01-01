import { ImagePlus, Loader2, RotateCw, X } from 'lucide-react';
import {
  ADMIN_UNAUTHORIZED_EVENT,
  adminPathParams,
  readStoredAdminAuth,
  writeStoredAdminAuth,
} from '@/api/client';
import { t } from '@/i18n';
import { useToast } from '@/providers/toast';

import { MAX_TICKET_IMAGES, TicketUploader, type UploaderProps } from '../../../../web-shared/TicketUploader';

export { MAX_TICKET_IMAGES, MAX_TICKET_IMAGE_BYTES, type UploadedTicketImage } from '../../../../web-shared/TicketUploader';

export function TicketImageUploader(props: UploaderProps) {
  const toast = useToast();
  return (
    <TicketUploader
      {...props}
      notify={toast.error}
      endpoint={() => `${import.meta.env.VITE_API_BASE_URL ?? ''}/api/v2/${encodeURIComponent(adminPathParams().secure_path)}/ticket/upload`}
      auth={() => readStoredAdminAuth()?.authData}
      handleStatus={(status, payload) => {
        const code = (payload as { code?: unknown } | null)?.code;
        if (status === 401 || (status === 403 && (code === 403000 || code === '403000'))) {
          writeStoredAdminAuth(null);
          window.dispatchEvent(new CustomEvent(ADMIN_UNAUTHORIZED_EVENT));
        }
      }}
      errorMessage={(payload) => {
        const msg = (payload as { message?: unknown } | null)?.message;
        return t(typeof msg === 'string' ? msg : 'Request failed, please try again later');
      }}
      labels={{
        maxCount: t('tickets.k025', { v0: MAX_TICKET_IMAGES }),
        onlyImages: t('tickets.k023'), tooLarge: t('tickets.k024'),
        retry: t('tickets.k026'), remove: t('tickets.k027'), add: t('tickets.k021'),
        hint: t('tickets.k022', { v0: MAX_TICKET_IMAGES }), failed: t('tickets.k028'),
      }}
      styles={{
        retry: 'inline-flex min-h-11 cursor-pointer items-center gap-1 rounded-lg bg-white px-3 py-1 text-[13px] font-semibold text-black',
        remove: 'absolute top-0 end-0 flex h-11 w-11 cursor-pointer items-center justify-center rounded-full bg-black/65 text-white hover:bg-black/85',
        hint: 'text-sm leading-relaxed text-secondary',
      }}
      icons={{
        retry: <RotateCw className="h-3 w-3" />,
        remove: <X className="h-3.5 w-3.5" />,
        add: <ImagePlus className="h-5 w-5" />,
        busy: <Loader2 className="h-4 w-4 animate-spin" />,
      }}
    />
  );
}
