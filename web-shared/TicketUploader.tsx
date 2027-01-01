import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';

export const MAX_TICKET_IMAGES = 5;
export const MAX_TICKET_IMAGE_BYTES = 5 * 1024 * 1024;

export interface UploadedTicketImage {
  url: string;
  size: number;
}

export interface UploaderProps {
  value: string[];
  onChange: (urls: string[]) => void;
  onUploadingChange?: (uploading: boolean) => void;
  disabled?: boolean;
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

interface UploadOptions {
  endpoint: () => string;
  auth: () => string | undefined;
  handleStatus: (status: number, payload: unknown) => void;
  errorMessage: (payload: unknown) => string;
  notify: (message: string) => void;
  labels: Record<'maxCount' | 'onlyImages' | 'tooLarge' | 'retry' | 'remove' | 'add' | 'hint' | 'failed', string>;
  icons: Record<'busy' | 'retry' | 'remove' | 'add', ReactNode>;
  styles: Record<'retry' | 'remove' | 'hint', string>;
}

export function TicketUploader({
  value, onChange, onUploadingChange, disabled,
  endpoint, auth, handleStatus, errorMessage, notify, labels, icons, styles,
}: UploaderProps & UploadOptions) {
  const [items, setItems] = useState<PendingImage[]>([]);
  const inputRef = useRef<HTMLInputElement>(null);
  const current = useRef(items);
  const requests = useRef(new Map<string, XMLHttpRequest>());
  const sequence = useRef(0);
  const uploading = useRef(onUploadingChange);

  // Read the latest list even when several XHRs complete in one render.
  function update(next: PendingImage[], emit = false) {
    current.current = next;
    setItems(next);
    if (emit) onChange(next.flatMap(item => item.url ? [item.url] : []));
  }

  useLayoutEffect(() => {
    uploading.current = onUploadingChange;
    onUploadingChange?.(items.some(it => it.status === 'uploading'));
  }, [items, onUploadingChange]);

  useLayoutEffect(() => {
    const kept = current.current.filter(it => !it.url || value.includes(it.url));
    const known = new Set(kept.map(it => it.url));
    for (const url of value) {
      if (known.has(url)) continue;
      known.add(url);
      kept.push({ key: 'ext-' + url, previewUrl: url, progress: 100, status: 'done', url });
    }
    if (kept.length !== current.current.length || kept.some((it, i) => it !== current.current[i])) {
      current.current = kept;
      setItems(kept);
    }
  }, [value]);

  useLayoutEffect(() => {
    const active = requests.current;
    return () => {
      const pending = [...active.values()];
      active.clear();
      pending.forEach(xhr => xhr.abort());
      current.current.forEach(it => { if (it.file) URL.revokeObjectURL(it.previewUrl); });
      uploading.current?.(false);
    };
  }, []);

  function start(item: PendingImage) {
    if (!item.file || requests.current.has(item.key)) return;
    const xhr = new XMLHttpRequest();
    requests.current.set(item.key, xhr);
    function patch(change: Partial<PendingImage>, emit = false) {
      update(current.current.map(it => it.key === item.key ? { ...it, ...change } : it), emit);
    }
    function fail(payload?: unknown) {
      if (requests.current.get(item.key) !== xhr) return;
      requests.current.delete(item.key);
      patch({ status: 'error', error: errorMessage(payload) });
    }
    xhr.upload.onprogress = e => {
      if (requests.current.get(item.key) === xhr && e.lengthComputable && e.total > 0) {
        patch({ progress: Math.round(e.loaded * 100 / e.total) });
      }
    };
    xhr.onerror = xhr.ontimeout = xhr.onabort = () => fail();
    xhr.onload = () => {
      if (requests.current.get(item.key) !== xhr) return;
      const payload = xhr.response as { status?: string; data?: UploadedTicketImage } | null;
      const url = payload?.data?.url;
      try {
        handleStatus(xhr.status, payload);
      } catch {
        fail();
        return;
      }
      if (xhr.status < 200 || xhr.status >= 300 || payload?.status === 'fail' || typeof url !== 'string' || !url) {
        fail(payload);
        return;
      }
      requests.current.delete(item.key);
      URL.revokeObjectURL(item.previewUrl);
      patch({ status: 'done', progress: 100, file: undefined, previewUrl: url, url }, true);
    };
    try {
      xhr.open('POST', endpoint());
      xhr.timeout = 60_000;
      xhr.responseType = 'json';
      const header = auth();
      if (header) xhr.setRequestHeader('Authorization', header);
      const form = new FormData();
      form.append('file', item.file);
      xhr.send(form);
    } catch {
      fail();
    }
  }

  function select(files: FileList | null) {
    if (!files?.length || disabled) return;
    const picked = Array.from(files).slice(0, Math.max(MAX_TICKET_IMAGES - current.current.length, 0));
    if (picked.length < files.length) notify(labels.maxCount);
    const next: PendingImage[] = [];
    for (const file of picked) {
      if (!file.type.startsWith('image/')) {
        notify(labels.onlyImages);
      } else if (file.size > MAX_TICKET_IMAGE_BYTES) {
        notify(labels.tooLarge);
      } else {
        next.push({
          key: String(++sequence.current), file, previewUrl: URL.createObjectURL(file),
          progress: 0, status: 'uploading',
        });
      }
    }
    if (next.length) {
      update([...current.current, ...next]);
      next.forEach(start);
    }
  }

  function remove(item: PendingImage) {
    const xhr = requests.current.get(item.key);
    requests.current.delete(item.key);
    xhr?.abort();
    if (item.file) URL.revokeObjectURL(item.previewUrl);
    update(current.current.filter(it => it.key !== item.key), true);
  }

  function retry(item: PendingImage) {
    update(current.current.map(it => it === item ? { ...it, progress: 0, status: 'uploading', error: undefined } : it));
    start(item);
  }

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
                {icons.busy}
                <span>{item.progress}%</span>
              </div>
            )}
            {item.status === 'error' && (
              <div className="absolute inset-0 flex flex-col items-center justify-center gap-1 bg-black/60 px-1 text-center">
                <span className="line-clamp-2 text-[10px] leading-tight text-white">
                  {item.error ?? labels.failed}
                </span>
                <button
                  type="button"
                  onClick={() => retry(item)}
                  className={styles.retry}
                >
                  {icons.retry}
                  {labels.retry}
                </button>
              </div>
            )}
            <button
              type="button"
              aria-label={labels.remove}
              onClick={() => remove(item)}
              className={styles.remove}
            >
              {icons.remove}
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
            {icons.add}
            <span>{labels.add}</span>
          </button>
        )}
      </div>
      <input
        ref={inputRef}
        type="file"
        accept="image/png,image/jpeg,image/gif,image/webp"
        multiple
        className="hidden"
        onChange={(e) => {
          select(e.target.files);
          e.target.value = '';
        }}
      />
      <p className={styles.hint}>
        {labels.hint}
      </p>
    </div>
  );
}
