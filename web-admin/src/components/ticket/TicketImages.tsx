import { ImagePlus, Loader2, RotateCw, X } from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import {
  ADMIN_UNAUTHORIZED_EVENT,
  ApiRequestError,
  adminPathParams,
  readStoredAdminAuth,
  writeStoredAdminAuth,
} from '@/api/client';
import { t } from '@/i18n';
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
  file: File;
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
    xhr.open('POST', `${base}/api/v2/${encodeURIComponent(adminPathParams().secure_path)}/ticket/upload`);
    const session = readStoredAdminAuth();
    if (session?.authData) xhr.setRequestHeader('Authorization', session.authData);
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable) onProgress(Math.round((e.loaded / e.total) * 100));
    };
    xhr.onload = () => {
      try {
        const payload = JSON.parse(xhr.responseText) as {
          status?: string;
          message?: string;
          data?: UploadedTicketImage | null;
        };
        if (
          xhr.status === 401 ||
          (xhr.status === 403 &&
            ((payload as { code?: unknown }).code === 403000 ||
              (payload as { code?: unknown }).code === '403000'))
        ) {
          writeStoredAdminAuth(null);
          window.dispatchEvent(new CustomEvent(ADMIN_UNAUTHORIZED_EVENT));
        }
        if (xhr.status >= 200 && xhr.status < 300 && payload.data?.url) {
          resolve(payload.data);
        } else {
          reject(
            new ApiRequestError(
              payload.message ?? 'Request failed, please try again later',
              xhr.status,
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
 * Image picker + uploader for the admin ticket reply box.
 *
 * Mirrors the user-side `TicketImages.tsx` uploader: selected files get
 * a local preview immediately, then upload in the background with
 * progress; a failed file can be retried or removed. The parent only
 * ever sees successfully uploaded URLs (`value`).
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
  const toast = useToast();
  const [items, setItems] = useState<PendingImage[]>([]);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const valueRef = useRef(value);
  valueRef.current = value;
  const xhrsRef = useRef(new Map<string, XMLHttpRequest>());
  const mountedRef = useRef(true);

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

  // Synchronous truth in itemsRef (mirrors user side): completion
  // callbacks must not build from render-time snapshots.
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
    [updateItems],
  );

  const handleSelect = (files: FileList | null) => {
    if (!files || files.length === 0) return;
    const slotsLeft = MAX_TICKET_IMAGES - itemsRef.current.length;
    const picked = Array.from(files).slice(0, Math.max(slotsLeft, 0));
    if (picked.length < files.length) {
      toast.error(t('tickets.k025', { v0: MAX_TICKET_IMAGES }));
    }
    const next: PendingImage[] = [];
    for (const file of picked) {
      if (!file.type.startsWith('image/')) {
        toast.error(t('tickets.k023'));
        continue;
      }
      if (file.size > MAX_TICKET_IMAGE_BYTES) {
        toast.error(t('tickets.k024'));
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
    if (target) URL.revokeObjectURL(target.previewUrl);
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
      itemsRef.current.forEach((it) => URL.revokeObjectURL(it.previewUrl));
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
                  {item.error ?? t('tickets.k028')}
                </span>
                <button
                  type="button"
                  onClick={() => retryItem(item)}
                  className="inline-flex min-h-11 cursor-pointer items-center gap-1 rounded-lg bg-white px-3 py-1 text-[13px] font-semibold text-black"
                >
                  <RotateCw className="h-3 w-3" />
                  {t('tickets.k026')}
                </button>
              </div>
            )}
            <button
              type="button"
              aria-label={t('tickets.k027')}
              onClick={() => removeItem(item.key)}
              className="absolute top-0 end-0 flex h-11 w-11 cursor-pointer items-center justify-center rounded-full bg-black/65 text-white hover:bg-black/85"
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
            <span>{t('tickets.k021')}</span>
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
      <p className="text-sm leading-relaxed text-secondary">
        {t('tickets.k022', { v0: MAX_TICKET_IMAGES })}
      </p>
    </div>
  );
}
