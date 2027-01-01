import type { ReactNode } from 'react';
import { Dialog, DialogTitle, DrawerContent } from '@/components/ui/dialog';
import { t } from '@/i18n';

/**
 * Shared detail-drawer shell for log rows (audit log, job-run log,
 * user login log): right slide-over, title, and a field list. All three
 * detail views use this so the drawer look and interaction stay identical.
 */
export function DetailDrawer({
  open,
  onClose,
  onCloseAutoFocus,
  title,
  children,
}: {
  open: boolean;
  onClose: () => void;
  onCloseAutoFocus?: (event: Event) => void;
  title: ReactNode;
  children: ReactNode;
}) {
  return (
    <Dialog open={open} onOpenChange={(o) => !o && onClose()}>
      <DrawerContent onCloseAutoFocus={onCloseAutoFocus}>
        <div className="space-y-5 pr-2">
          <DialogTitle className="text-base font-semibold">{title}</DialogTitle>
          <dl className="space-y-3 text-sm">{children}</dl>
        </div>
      </DrawerContent>
    </Dialog>
  );
}

/** One label/value row inside a `DetailDrawer`. */
export function DetailField({
  label,
  children,
}: {
  label: string;
  children: ReactNode;
}) {
  return (
    <div>
      <dt className="text-xs text-muted">{label}</dt>
      <dd className="mt-0.5">{children}</dd>
    </div>
  );
}

/** Success/failure badge shared by the log tables and their drawers. */
export function ResultBadge({ success }: { success: boolean }) {
  return success ? (
    <span className="rounded bg-emerald-500/10 px-2 py-0.5 text-xs font-medium text-emerald-600 dark:text-emerald-400">
      {t('subscribeGuard.k058')}
    </span>
  ) : (
    <span className="rounded bg-danger/10 px-2 py-0.5 text-xs font-medium text-danger">
      {t('updates.k007')}
    </span>
  );
}
