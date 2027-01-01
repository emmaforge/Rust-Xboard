import { useEffect, useRef, useState } from 'react';
import { t } from '../i18n';
import { Button } from './ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from './ui/dialog';
import { useToast } from '../providers/toast';

export type LogCleanupRange = '7d' | '30d' | '90d' | 'all';

const RANGE_LABEL_KEY: Record<LogCleanupRange, string> = {
  '7d': 'logCleanup.k003',
  '30d': 'logCleanup.k004',
  '90d': 'logCleanup.k005',
  all: 'logCleanup.k006',
};

export interface LogCleanupDialogProps {
  open: boolean;
  onClose: () => void;
  /** Display name of the log table being cleaned, e.g. 用户登录日志. */
  logName: string;
  /** Calls the backend cleanup endpoint; dryRun=true only counts rows.
   * `before` is an RFC 3339 UTC timestamp (custom date); when set it
   * overrides `range` on the backend. Mail and Telegram support it. */
  cleanup: (
    range: LogCleanupRange,
    dryRun: boolean,
    before?: string,
  ) => Promise<{ matched: number; deleted: number }>;
  /** Called after a successful delete so the page can refresh its list. */
  onDeleted: () => void;
  /** Show the custom-date input. */
  allowCustomBefore?: boolean;
}

export function LogCleanupDialog(props: LogCleanupDialogProps) {
  // Mount fresh for each opening so that even the first preview uses 30 days.
  return props.open ? <CleanupForm {...props} /> : null;
}

function CleanupForm({ onClose, logName, cleanup, onDeleted, allowCustomBefore }: LogCleanupDialogProps) {
  const [range, setRange] = useState<LogCleanupRange>('30d');
  const [customBefore, setCustomBefore] = useState('');
  const [preview, setPreview] = useState<{ key: string; count: number | null }>();
  const [deleting, setDeleting] = useState(false);
  const toast = useToast();

  // The panel uses Beijing wall time, independent of the browser's zone.
  const cutoff = allowCustomBefore && customBefore ? Date.parse(customBefore + '+08:00') : undefined;
  const invalid = cutoff !== undefined && !Number.isFinite(cutoff);
  const customBeforeIso = invalid || cutoff === undefined ? undefined : new Date(cutoff).toISOString();
  const key = range + ':' + (customBeforeIso ?? '');
  const matched = invalid ? null : preview?.key === key ? preview.count : undefined;
  const canDelete = !deleting && matched != null && matched > 0;
  const cleanupRef = useRef(cleanup);
  cleanupRef.current = cleanup;

  useEffect(() => {
    let cancelled = false;
    setPreview(undefined);
    if (invalid) return;
    async function load() {
      let count = null;
      try {
        const { matched } = await cleanupRef.current(range, true, customBeforeIso);
        if (Number.isSafeInteger(matched) && matched >= 0) count = matched;
      } catch {
        // A failed count leaves confirmation disabled.
      }
      if (!cancelled) setPreview({ key, count });
    }
    void load();
    return () => { cancelled = true; };
  }, [range, customBeforeIso, key, invalid]);

  async function handleDelete() {
    if (!canDelete) return;
    setDeleting(true);
    try {
      const res = await cleanupRef.current(range, false, customBeforeIso);
      if (!Number.isSafeInteger(res.deleted) || res.deleted < 0) throw new Error('Invalid delete count');
      toast.success(t('logCleanup.k014', { count: res.deleted }));
      onDeleted();
      onClose();
    } catch {
      toast.error(t('logCleanup.k016'));
    } finally {
      setDeleting(false);
    }
  }

  return (
    <Dialog open onOpenChange={(next) => !next && !deleting && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{t('logCleanup.k017', { logName })}</DialogTitle>
          <DialogDescription>{t('logCleanup.k009')}</DialogDescription>
        </DialogHeader>

        <div className="space-y-3">
          <div>
            <div className="mb-2 text-sm font-medium text-foreground">{t('logCleanup.k002')}</div>
            <div className="flex flex-wrap gap-2">
              {(Object.keys(RANGE_LABEL_KEY) as LogCleanupRange[]).map((r) => (
                <Button
                  key={r}
                  type="button"
                  variant={range === r ? 'default' : 'outline'}
                  size="sm"
                  disabled={deleting}
                  onClick={() => setRange(r)}
                >
                  {t(RANGE_LABEL_KEY[r])}
                </Button>
              ))}
            </div>
          </div>

          {allowCustomBefore && (
            <div>
              <div className="mb-2 text-sm font-medium text-foreground">
                {t('logCleanup.k018')}
              </div>
              <input
                type="datetime-local"
                className="w-full rounded-lg border border-border bg-background px-3 py-2 text-sm text-foreground"
                value={customBefore}
                disabled={deleting}
                onChange={(e) => setCustomBefore(e.target.value)}
              />
              <p className="mt-1 text-xs text-muted">{t('logCleanup.k019')}</p>
            </div>
          )}

          <div className="rounded-xl border border-border bg-subtle/60 px-3 py-2.5 text-sm text-secondary">
            {matched === undefined ? t('logCleanup.k010')
              : matched === null ? t('logCleanup.k015')
              : matched === 0 ? t('logCleanup.k008')
              : t('logCleanup.k007', { count: matched })}
          </div>
        </div>

        <div className="flex justify-end gap-2">
          <Button type="button" variant="outline" onClick={onClose} disabled={deleting}>
            {t('logCleanup.k011')}
          </Button>
          <Button
            type="button"
            variant="danger"
            onClick={handleDelete}
            disabled={!canDelete}
          >
            {deleting ? t('logCleanup.k013') : t('logCleanup.k012')}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
