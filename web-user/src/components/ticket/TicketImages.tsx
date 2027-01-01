import { ChevronLeft, ChevronRight, ImagePlus, Loader2, RotateCw, X } from 'lucide-react';
import { useEffect, useState } from 'react';
import {
  extractErrorCode,
  extractErrorMessage,
  readStoredAuth,
  UNAUTHORIZED_EVENT,
  writeStoredAuth,
} from '@/api/client';
import { isSafeImageUrl } from '@/lib/safeUrl';
import { Button } from '@/components/ui/button';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

import { MAX_TICKET_IMAGES, TicketUploader, type UploaderProps } from '../../../../web-shared/TicketUploader';

export { MAX_TICKET_IMAGES, MAX_TICKET_IMAGE_BYTES, type UploadedTicketImage } from '../../../../web-shared/TicketUploader';

export function TicketImageUploader(props: UploaderProps) {
  const { t } = useI18n();
  const toast = useToast();
  return (
    <TicketUploader
      {...props}
      notify={toast.error}
      endpoint={() => `${import.meta.env.VITE_API_BASE_URL ?? ''}/api/v1/user/ticket/upload`}
      auth={() => readStoredAuth()?.authData}
      handleStatus={(status, payload) => {
        const code = extractErrorCode(payload);
        if (status === 401 || (status === 403 && (code === null || code === 403000))) {
          writeStoredAuth(null);
          window.dispatchEvent(new CustomEvent(UNAUTHORIZED_EVENT));
        }
      }}
      errorMessage={(payload) => t(extractErrorMessage(payload))}
      labels={{
        maxCount: t('ticket.image.maxCount', { count: MAX_TICKET_IMAGES }),
        onlyImages: t('ticket.image.onlyImages'), tooLarge: t('ticket.image.tooLarge'),
        retry: t('ticket.image.retry'), remove: t('ticket.image.remove'), add: t('ticket.image.add'),
        hint: t('ticket.image.hint', { count: MAX_TICKET_IMAGES }), failed: t('ticket.image.uploadFailed'),
      }}
      styles={{
        retry: 'inline-flex cursor-pointer items-center gap-1 rounded bg-white px-1.5 py-0.5 text-[11px] font-medium text-black',
        remove: 'absolute top-1 end-1 cursor-pointer rounded-full bg-black/65 p-0.5 text-white hover:bg-black/85',
        hint: 'text-[11px] leading-relaxed text-muted',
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

/**
 * Thumbnails for one message's images (direct uploads + allowlisted
 * image-host links). Rendered with plain `<img>` tags — the URL is never
 * injected as HTML. A failed load shows a placeholder instead of a
 * broken layout. Click opens the lightbox.
 */
export function TicketMessageImages({
  images,
  linkedImages,
  onPreview,
}: {
  images: string[];
  linkedImages: string[];
  onPreview: (urls: string[], index: number) => void;
}) {
  const { t } = useI18n();
  const [failed, setFailed] = useState<Set<string>>(new Set());
  const all = [...images, ...linkedImages].filter((url) => isSafeImageUrl(url));
  if (all.length === 0) return null;
  return (
    <div className="mt-2 flex flex-wrap gap-2">
      {all.map((url, idx) =>
        failed.has(url) ? (
          <div
            key={`${url}-${idx}`}
            className="flex h-20 w-20 items-center justify-center rounded-lg border border-border bg-subtle px-2 text-center text-[11px] text-muted"
          >
            {t('ticket.image.loadFailed')}
          </div>
        ) : (
          <button
            key={`${url}-${idx}`}
            type="button"
            onClick={() => onPreview(all, idx)}
            className="h-20 w-20 cursor-pointer overflow-hidden rounded-lg border border-border bg-subtle transition-opacity hover:opacity-85"
          >
            <img
              src={url}
              alt=""
              loading="lazy"
              referrerPolicy="no-referrer"
              onError={() => setFailed((prev) => new Set(prev).add(url))}
              className="h-full w-full object-cover"
            />
          </button>
        ),
      )}
    </div>
  );
}

/** Full-size image viewer opened from a message thumbnail. */
export function TicketImageLightbox({
  urls,
  index,
  onClose,
  onIndexChange,
}: {
  urls: string[];
  index: number;
  onClose: () => void;
  onIndexChange: (index: number) => void;
}) {
  const { t } = useI18n();
  const [failed, setFailed] = useState(false);
  const current = urls[index];

  useEffect(() => {
    setFailed(false);
  }, [index, current]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
      if (e.key === 'ArrowLeft' && index > 0) onIndexChange(index - 1);
      if (e.key === 'ArrowRight' && index < urls.length - 1) onIndexChange(index + 1);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [index, urls.length, onClose, onIndexChange]);

  if (!current) return null;
  return (
    <div
      className="fixed inset-0 z-50 flex flex-col items-center justify-center bg-black/85 p-4 [touch-action:pinch-zoom]"
      onClick={onClose}
      role="dialog"
      aria-modal="true"
      aria-label={t('ticket.image.preview')}
    >
      <div className="flex w-full max-w-3xl items-center justify-between text-white">
        <span className="text-xs tabular-nums">
          {index + 1} / {urls.length}
        </span>
        <Button variant="ghost" size="sm" onClick={onClose} className="text-white hover:bg-white/15">
          <X className="h-4 w-4" />
          <span>{t('common.close')}</span>
        </Button>
      </div>
      <div
        className="flex min-h-0 flex-1 items-center justify-center gap-2"
        onClick={(e) => e.stopPropagation()}
      >
        {urls.length > 1 && (
          <Button
            variant="ghost"
            size="sm"
            disabled={index === 0}
            onClick={() => onIndexChange(index - 1)}
            aria-label={t('common.prevPage')}
            className="shrink-0 text-white hover:bg-white/15 disabled:opacity-30"
          >
            <ChevronLeft className="h-5 w-5 rtl:rotate-180" />
          </Button>
        )}
        {failed ? (
          <div className="rounded-xl border border-white/20 px-6 py-10 text-sm text-white/80">
            {t('ticket.image.loadFailed')}
          </div>
        ) : (
          <img
            src={current}
            alt=""
            referrerPolicy="no-referrer"
            onError={() => setFailed(true)}
            className="max-h-[80dvh] max-w-full rounded-lg object-contain"
          />
        )}
        {urls.length > 1 && (
          <Button
            variant="ghost"
            size="sm"
            disabled={index === urls.length - 1}
            onClick={() => onIndexChange(index + 1)}
            aria-label={t('common.nextPage')}
            className="shrink-0 text-white hover:bg-white/15 disabled:opacity-30"
          >
            <ChevronRight className="h-5 w-5 rtl:rotate-180" />
          </Button>
        )}
      </div>
      {isSafeImageUrl(current) && (
      <a
        href={current}
        target="_blank"
        rel="noreferrer"
        onClick={(e) => e.stopPropagation()}
        className="mt-2 max-w-full truncate text-xs text-white/70 underline hover:text-white"
      >
        {current}
      </a>
      )}
    </div>
  );
}
