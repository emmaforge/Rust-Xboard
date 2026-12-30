import { ChevronLeft, ChevronRight, ImagePlus, Loader2, RotateCw, X } from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import {
  ApiRequestError,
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

export const MAX_TICKET_IMAGES = 5;
export const MAX_TICKET_IMAGE_BYTES = 5 * 1024 * 1024;
const ACCEPTED_MIME = 'image/png,image/jpeg,image/gif,image/webp';

export interface UploadedTicketImage {
  url: string;
  size: number;
}

interface PendingImage {
  key: string;
  file?: File;
  previewUrl: string;
  progress: number;
  status: 'uploading' | 'done' | 'error';
  error?: string;
  url?: string;
}

function uploadTicketImage(
  file: File,
  onProgress: (pct: number) => void,
  registerXhr: (xhr: XMLHttpRequest) => void,
): Promise<UploadedTicketImage> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    registerXhr(xhr);
    xhr.timeout = 60_000;
    const base = import.meta.env.VITE_API_BASE_URL ?? '';
    xhr.open('POST', `${base}/api/v1/user/ticket/upload`);
    const session = readStoredAuth();
    if (session?.authData) xhr.setRequestHeader('Authorization', session.authData);
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable) onProgress(Math.round((e.loaded / e.total) * 100));
    };
    xhr.onload = () => {
      try {
        const payload = JSON.parse(xhr.responseText) as {
          status?: string;
          message?: string;
          code?: number | null;
          data?: UploadedTicketImage | null;
        };
        const code = extractErrorCode(payload);
        if (xhr.status === 401 || (xhr.status === 403 && (code === null || code === 403000))) {
          writeStoredAuth(null);
          window.dispatchEvent(new CustomEvent(UNAUTHORIZED_EVENT));
        }
        if (xhr.status >= 200 && xhr.status < 300 && payload.data?.url) {
          resolve(payload.data);
        } else {
          reject(
            new ApiRequestError(
              extractErrorMessage(payload),
              xhr.status,
              extractErrorCode(payload),
            ),
          );
        }
      } catch {
        reject(new ApiRequestError('Request failed, please try again later', xhr.status));
      }
    };
    xhr.onerror = () =>
      reject(new ApiRequestError('Request failed, please try again later', xhr.status || 0));
    xhr.ontimeout = () =>
      reject(new ApiRequestError('Request failed, please try again later', 0));
    xhr.onabort = () => reject(new ApiRequestError('aborted', 0));
    const form = new FormData();
    form.append('file', file);
    xhr.send(form);
  });
}

/**
 * Image picker + uploader for ticket create/reply.
 *
 * Selected files get a local preview immediately, then upload in the
 * background with progress; a failed file can be retried or removed.
 * The parent only ever sees successfully uploaded URLs (`value`).
 */
export function TicketImageUploader({
  value,
  onChange,
  onUploadingChange,
  disabled,
}: {
  value: string[];
  onChange: (urls: string[]) => void;
  onUploadingChange?: (uploading: boolean) => void;
  disabled?: boolean;
}) {
  const { t } = useI18n();
  const toast = useToast();
  const [items, setItems] = useState<PendingImage[]>([]);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const valueRef = useRef(value);
  valueRef.current = value;
  const xhrsRef = useRef(new Map<string, XMLHttpRequest>());
  const mountedRef = useRef(true);

  // Controlled sync: parent clearing `value` (after a successful
  // submit) must clear done thumbnails too, and externally supplied
  // URLs appear as done items. Uploading/error items are untouched.
  useEffect(() => {
    setItems((prev) => {
      const kept = prev.filter(
        (it) => it.status !== 'done' || (it.url !== undefined && value.includes(it.url)),
      );
      const known = new Set(kept.map((it) => it.url).filter(Boolean));
      const added: PendingImage[] = value
        .filter((url) => !known.has(url))
        .map((url) => ({
          key: `ext-${url}`,
          previewUrl: url,
          progress: 100,
          status: 'done' as const,
          url,
        }));
      if (kept.length === prev.length && added.length === 0) return prev;
      const next = [...kept, ...added];
      itemsRef.current = next;
      return next;
    });
  }, [value]);

  useEffect(() => {
    onUploadingChange?.(items.some((it) => it.status === 'uploading'));
  }, [items, onUploadingChange]);

  const emit = useCallback(
    (nextItems: PendingImage[]) => {
      const urls = nextItems
        .filter((it) => it.status === 'done' && it.url)
        .map((it) => it.url as string);
      onChange(urls);
    },
    [onChange],
  );

  // Round-5 U5: itemsRef is the synchronous truth. Completion
  // callbacks used to build `next` from a render-time snapshot, so
  // two near-simultaneous completions overwrote each other and one
  // image stayed "uploading" forever (submit permanently disabled).
  const updateItems = useCallback(
    (fn: (prev: PendingImage[]) => PendingImage[], emitAfter = false) => {
      const next = fn(itemsRef.current);
      itemsRef.current = next;
      setItems(next);
      if (emitAfter) emit(next);
    },
    [emit],
  );

  const startUpload = useCallback(
    (item: PendingImage) => {
      if (!item.file) return;
      void uploadTicketImage(
        item.file,
        (pct) => {
          updateItems((prev) =>
            prev.map((it) => (it.key === item.key ? { ...it, progress: pct } : it)),
          );
        },
        (xhr) => xhrsRef.current.set(item.key, xhr),
      )
        .then((uploaded) => {
          xhrsRef.current.delete(item.key);
          if (!mountedRef.current) return;
          if (!itemsRef.current.some((it) => it.key === item.key)) return;
          updateItems(
            (prev) =>
              prev.map((it) =>
                it.key === item.key
                  ? { ...it, status: 'done' as const, progress: 100, url: uploaded.url }
                  : it,
              ),
            true,
          );
        })
        .catch((err: unknown) => {
          xhrsRef.current.delete(item.key);
          if (!mountedRef.current) return;
          if (err instanceof ApiRequestError && err.message === 'aborted') return;
          const message =
            err instanceof ApiRequestError
              ? t(err.message)
              : t('Request failed, please try again later');
          updateItems((prev) =>
            prev.map((it) =>
              it.key === item.key ? { ...it, status: 'error' as const, error: message } : it,
            ),
          );
        });
    },
    [t, updateItems],
  );

  const handleSelect = (files: FileList | null) => {
    if (!files || files.length === 0) return;
    const slotsLeft = MAX_TICKET_IMAGES - itemsRef.current.length;
    const picked = Array.from(files).slice(0, Math.max(slotsLeft, 0));
    if (picked.length < files.length) {
      toast.error(t('ticket.image.maxCount', { count: MAX_TICKET_IMAGES }));
    }
    const next: PendingImage[] = [];
    for (const file of picked) {
      if (!file.type.startsWith('image/')) {
        toast.error(t('ticket.image.onlyImages'));
        continue;
      }
      if (file.size > MAX_TICKET_IMAGE_BYTES) {
        toast.error(t('ticket.image.tooLarge'));
        continue;
      }
      next.push({
        key: `${Date.now()}-${Math.random().toString(36).slice(2)}`,
        file,
        previewUrl: URL.createObjectURL(file),
        progress: 0,
        status: 'uploading',
      });
    }
    if (next.length === 0) return;
    updateItems((prev) => [...prev, ...next]);
    next.forEach(startUpload);
  };

  const removeItem = (key: string) => {
    xhrsRef.current.get(key)?.abort();
    xhrsRef.current.delete(key);
    const target = itemsRef.current.find((it) => it.key === key);
    if (target?.file) URL.revokeObjectURL(target.previewUrl);
    updateItems((prev) => prev.filter((it) => it.key !== key), true);
  };

  const retryItem = (item: PendingImage) => {
    updateItems((prev) =>
      prev.map((it) =>
        it.key === item.key ? { ...it, status: 'uploading' as const, progress: 0, error: undefined } : it,
      ),
    );
    startUpload(item);
  };

  // Abort uploads and revoke previews on unmount.
  useEffect(() => {
    mountedRef.current = true;
    const xhrs = xhrsRef.current;
    return () => {
      mountedRef.current = false;
      xhrs.forEach((xhr) => xhr.abort());
      xhrs.clear();
      itemsRef.current.forEach((it) => {
        if (it.file) URL.revokeObjectURL(it.previewUrl);
      });
      onUploadingChange?.(false);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const full = items.length >= MAX_TICKET_IMAGES;

  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-2">
        {items.map((item) => (
          <div
            key={item.key}
            className="relative h-20 w-20 overflow-hidden rounded-lg border border-border bg-subtle"
          >
            <img
              src={item.url ?? item.previewUrl}
              alt=""
              className="h-full w-full object-cover"
            />
            {item.status === 'uploading' && (
              <div className="absolute inset-0 flex flex-col items-center justify-center gap-1 bg-black/55 text-[11px] font-medium text-white">
                <Loader2 className="h-4 w-4 animate-spin" />
                <span>{item.progress}%</span>
              </div>
            )}
            {item.status === 'error' && (
              <div className="absolute inset-0 flex flex-col items-center justify-center gap-1 bg-black/60 px-1 text-center">
                <span className="line-clamp-2 text-[10px] leading-tight text-white">
                  {item.error ?? t('ticket.image.uploadFailed')}
                </span>
                <button
                  type="button"
                  onClick={() => retryItem(item)}
                  className="inline-flex cursor-pointer items-center gap-1 rounded bg-white px-1.5 py-0.5 text-[11px] font-medium text-black"
                >
                  <RotateCw className="h-3 w-3" />
                  {t('ticket.image.retry')}
                </button>
              </div>
            )}
            <button
              type="button"
              aria-label={t('ticket.image.remove')}
              onClick={() => removeItem(item.key)}
              className="absolute top-1 end-1 cursor-pointer rounded-full bg-black/65 p-0.5 text-white hover:bg-black/85"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        ))}
        {!full && (
          <button
            type="button"
            disabled={disabled}
            onClick={() => inputRef.current?.click()}
            className="flex h-20 w-20 cursor-pointer flex-col items-center justify-center gap-1 rounded-lg border border-dashed border-border bg-surface text-xs text-secondary transition-colors hover:border-brand hover:text-brand disabled:cursor-not-allowed disabled:opacity-50"
          >
            <ImagePlus className="h-5 w-5" />
            <span>{t('ticket.image.add')}</span>
          </button>
        )}
      </div>
      <input
        ref={inputRef}
        type="file"
        accept={ACCEPTED_MIME}
        multiple
        className="hidden"
        onChange={(e) => {
          handleSelect(e.target.files);
          e.target.value = '';
        }}
      />
      <p className="text-[11px] leading-relaxed text-muted">
        {t('ticket.image.hint', { count: MAX_TICKET_IMAGES })}
      </p>
    </div>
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
