import { ImagePlus, Loader2, RotateCw, X } from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { ApiRequestError, adminPathParams, readStoredAdminAuth } from '@/api/client';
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
): Promise<UploadedTicketImage> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    const base = import.meta.env.VITE_API_BASE_URL ?? '';
    xhr.open('POST', `${base}/api/v2/${adminPathParams().secure_path}/ticket/upload`);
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
  disabled,
}: {
  value: string[];
  onChange: (urls: string[]) => void;
  disabled?: boolean;
}) {
  const toast = useToast();
  const [items, setItems] = useState<PendingImage[]>([]);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const valueRef = useRef(value);
  valueRef.current = value;

  const emit = useCallback(
    (nextItems: PendingImage[]) => {
      const urls = nextItems
        .filter((it) => it.status === 'done' && it.url)
        .map((it) => it.url as string);
      onChange(urls);
    },
    [onChange],
  );

  const startUpload = useCallback(
    (item: PendingImage) => {
      void uploadTicketImage(item.file, (pct) => {
        setItems((prev) =>
          prev.map((it) => (it.key === item.key ? { ...it, progress: pct } : it)),
        );
      })
        .then((uploaded) => {
          setItems((prev) => {
            const next = prev.map((it) =>
              it.key === item.key
                ? { ...it, status: 'done' as const, progress: 100, url: uploaded.url }
                : it,
            );
            emit(next);
            return next;
          });
        })
        .catch((err: unknown) => {
          const message =
            err instanceof ApiRequestError
              ? t(err.message)
              : t('Request failed, please try again later');
          setItems((prev) =>
            prev.map((it) =>
              it.key === item.key ? { ...it, status: 'error' as const, error: message } : it,
            ),
          );
        });
    },
    [emit],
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
    setItems((prev) => [...prev, ...next]);
    next.forEach(startUpload);
  };

  const removeItem = (key: string) => {
    setItems((prev) => {
      const target = prev.find((it) => it.key === key);
      if (target) URL.revokeObjectURL(target.previewUrl);
      const next = prev.filter((it) => it.key !== key);
      emit(next);
      return next;
    });
  };

  const retryItem = (item: PendingImage) => {
    setItems((prev) =>
      prev.map((it) =>
        it.key === item.key ? { ...it, status: 'uploading' as const, progress: 0, error: undefined } : it,
      ),
    );
    startUpload(item);
  };

  // Revoke previews on unmount.
  useEffect(
    () => () => {
      itemsRef.current.forEach((it) => URL.revokeObjectURL(it.previewUrl));
    },
    [],
  );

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
                  className="inline-flex cursor-pointer items-center gap-1 rounded bg-white px-1.5 py-0.5 text-[11px] font-medium text-black"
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
      <p className="text-[11px] leading-relaxed text-muted">
        {t('tickets.k022', { v0: MAX_TICKET_IMAGES })}
      </p>
    </div>
  );
}
