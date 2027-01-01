import * as DialogPrimitive from '@radix-ui/react-dialog';
import { X } from 'lucide-react';
import type { ComponentPropsWithoutRef, HTMLAttributes } from 'react';
import { cn } from '@/lib/utils';
import { useI18n } from '@/providers/i18n';

export const Dialog = DialogPrimitive.Root;
export const DialogTrigger = DialogPrimitive.Trigger;
export const DialogClose = DialogPrimitive.Close;

export function DialogOverlay({
  className,
  ...props
}: ComponentPropsWithoutRef<typeof DialogPrimitive.Overlay>) {
  return (
    <DialogPrimitive.Overlay
      className={cn(
        'fixed inset-0 z-50 [touch-action:pinch-zoom] overscroll-contain xb-overlay bg-black/40 backdrop-blur-[2px] transition-opacity duration-180',
        className,
      )}
      {...props}
    />
  );
}

export function DialogContent({
  className,
  children,
  ...props
}: ComponentPropsWithoutRef<typeof DialogPrimitive.Content>) {
  const { t } = useI18n();
  return (
    <DialogPrimitive.Portal>
      <DialogOverlay />
      <DialogPrimitive.Content
        className={cn(
          'fixed top-1/2 left-1/2 z-50 grid w-[calc(100dvw-2rem)] max-w-lg max-h-[90dvh] overflow-x-hidden overflow-y-auto overscroll-contain [touch-action:pan-x_pan-y_pinch-zoom] [&>*]:min-w-0 -translate-x-1/2 -translate-y-1/2 gap-5 xb-dialog-pop rounded-3xl border border-border/60 xb-glass p-6 sm:p-7 text-foreground shadow-[var(--shadow-elevated)] transition-[opacity,transform] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)]',
          className,
        )}
        {...props}
      >
        {children}
        <DialogPrimitive.Close
          className="absolute top-1.5 end-1.5 grid size-11 place-items-center rounded-xl text-muted hover:bg-subtle hover:text-foreground focus-visible:outline-2 focus-visible:outline-brand transition-colors duration-150 cursor-pointer"
          aria-label={t('common.close')}
        >
          <X className="h-4 w-4" />
        </DialogPrimitive.Close>
      </DialogPrimitive.Content>
    </DialogPrimitive.Portal>
  );
}

export function DialogHeader({
  className,
  ...props
}: HTMLAttributes<HTMLDivElement>) {
  return <div className={cn('flex flex-col gap-1.5 pe-7 text-start', className)} {...props} />;
}

export function DialogTitle({
  className,
  ...props
}: ComponentPropsWithoutRef<typeof DialogPrimitive.Title>) {
  return (
    <DialogPrimitive.Title
      className={cn('text-lg font-semibold leading-snug text-foreground', className)}
      {...props}
    />
  );
}

export function DialogDescription({
  className,
  ...props
}: ComponentPropsWithoutRef<typeof DialogPrimitive.Description>) {
  return (
    <DialogPrimitive.Description
      className={cn('text-sm text-secondary', className)}
      {...props}
    />
  );
}
