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

const RANGES: LogCleanupRange[] = ['7d', '30d', '90d', 'all'];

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
   * overrides `range` on the backend. Only the mail-log page sets it. */
  cleanup: (
    range: LogCleanupRange,
    dryRun: boolean,
    before?: string,
  ) => Promise<{ matched: number; deleted: number }>;
  /** Called after a successful delete so the page can refresh its list. */
  onDeleted: () => void;
  /** Show the custom-date input (mail-log page only). */
  allowCustomBefore?: boolean;
}

/**
 * Shared "清理日志" confirm dialog for the log pages. The caller picks
 * a range (keep last 7/30/90 days, or delete all); the dialog first previews
 * how many rows the range would delete and only deletes after confirmation.
 * Deleted rows cannot be recovered. When `allowCustomBefore` is set, the
 * caller may also pick an exact date — it overrides the range preset.
 */
export function LogCleanupDialog({
  open,
  onClose,
  logName,
  cleanup,
  onDeleted,
  allowCustomBefore = false,
}: LogCleanupDialogProps) {
  const [range, setRange] = useState<LogCleanupRange>('30d');
  const [customBefore, setCustomBefore] = useState('');
  const [matched, setMatched] = useState<number | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [previewFailed, setPreviewFailed] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const toast = useToast();

  // Round-8 C8-P2-5: the custom cutoff is entered as Beijing
  // wall-clock time (panel display timezone), converted to UTC
  // here regardless of the browser's zone.
  const customBeforeIso = (() => {
    if (!allowCustomBefore || customBefore.trim() === '') return undefined;
    const m = customBefore.match(/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})/);
    if (!m) return undefined;
    const utc = Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5]) - 8 * 3600_000;
    return new Date(utc).toISOString();
  })();

  // Reset range/custom on every open (a stale 'all' from last time
  // must not greet the admin).
  useEffect(() => {
    if (open) {
      setRange('30d');
      setCustomBefore('');
    }
  }, [open ]);

  // The parent usually passes an inline `cleanup` closure; keep it in a ref
  // so the preview effect only re-runs on open/range/date changes.
  const cleanupRef = useRef(cleanup);
  cleanupRef.current = cleanup;

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    setMatched(null);
    setPreviewFailed(false);
    setPreviewing(true);
    cleanupRef
      .current(range, true, customBeforeIso)
      .then((res) => {
        if (cancelled) return;
        setMatched(res.matched);
      })
      .catch(() => {
        if (cancelled) return;
        setPreviewFailed(true);
      })
      .finally(() => {
        if (!cancelled) setPreviewing(false);
      });
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, range, customBeforeIso]);

  async function handleDelete() {
    if (matched === null || matched === 0 || deleting) return;
    setDeleting(true);
    try {
      const res = await cleanupRef.current(range, false, customBeforeIso);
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
    <Dialog open={open} onOpenChange={(next) => !next && !deleting && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{t('logCleanup.k017', { logName })}</DialogTitle>
          <DialogDescription>{t('logCleanup.k009')}</DialogDescription>
        </DialogHeader>

        <div className="space-y-3">
          <div>
            <div className="mb-2 text-sm font-medium text-foreground">{t('logCleanup.k002')}</div>
            <div className="flex flex-wrap gap-2">
              {RANGES.map((r) => (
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
            {previewing
              ? t('logCleanup.k010')
              : previewFailed
                ? t('logCleanup.k015')
                : matched === null
                  ? t('logCleanup.k010')
                  : matched === 0
                    ? t('logCleanup.k008')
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
            disabled={deleting || previewing || matched === null || matched === 0}
          >
            {deleting ? t('logCleanup.k013') : t('logCleanup.k012')}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
