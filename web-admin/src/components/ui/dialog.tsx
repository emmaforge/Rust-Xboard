import * as DialogPrimitive from '@radix-ui/react-dialog';
import { X } from 'lucide-react';
import type { ComponentPropsWithoutRef, HTMLAttributes } from 'react';
import { cn } from '@/lib/utils';
import { t } from '@/i18n';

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
  disableOverlayDismiss,
  onPointerDownOutside,
  ...props
}: ComponentPropsWithoutRef<typeof DialogPrimitive.Content> & {
  /**
   * 表单弹窗专用:禁止点遮罩关闭,避免误触丢弃未保存的编辑内容;
   * 只允许右上角 X / 取消按钮关闭。ESC 保留(有意的键盘操作)。
   * 确认弹窗不要用(点外面关 = 取消,保留默认行为)。
   * 对话框内的浮层(如下拉选择、优惠券时间选择器)不受影响:
   * 它们在对话框的 React 树内,Radix 不会把其中的 pointerdown
   * 当作 outside 交互;这里只拦截真正落在遮罩上的点击。
   */
  disableOverlayDismiss?: boolean;
}) {
  return (
    <DialogPrimitive.Portal>
      <DialogOverlay />
      <DialogPrimitive.Content
        className={cn(
          'fixed top-1/2 left-1/2 z-50 grid w-[calc(100dvw-2rem)] max-w-xl max-h-[90dvh] overflow-x-hidden overflow-y-auto overscroll-contain [touch-action:pan-x_pan-y_pinch-zoom] [&>*]:min-w-0 -translate-x-1/2 -translate-y-1/2 gap-4 xb-dialog-pop rounded-3xl border border-border/60 xb-glass p-6 text-foreground shadow-[var(--shadow-elevated)] transition-[opacity,transform] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)]',
          className,
        )}
        {...props}
        onPointerDownOutside={(event) => {
          if (disableOverlayDismiss) event.preventDefault();
          onPointerDownOutside?.(event);
        }}
      >
        {children}
        <DialogPrimitive.Close
          className="absolute top-3 right-3 flex h-11 w-11 items-center justify-center rounded-full text-muted hover:bg-subtle hover:text-foreground transition-colors duration-150 cursor-pointer"
          aria-label={t('common.close')}
        >
          <X className="h-4 w-4" />
        </DialogPrimitive.Close>
      </DialogPrimitive.Content>
    </DialogPrimitive.Portal>
  );
}

/**
 * Right-side slide-over drawer built on Radix Dialog for complex editors & advanced filter sheets.
 */
export function DrawerContent({
  className,
  children,
  disableOverlayDismiss,
  onPointerDownOutside,
  ...props
}: ComponentPropsWithoutRef<typeof DialogPrimitive.Content> & {
  /** 同 DialogContent:表单抽屉禁止点遮罩关闭,见上。确认/详情抽屉不要用。 */
  disableOverlayDismiss?: boolean;
}) {
  return (
    <DialogPrimitive.Portal>
      <DialogOverlay />
      <DialogPrimitive.Content
        className={cn(
          'fixed inset-y-0 right-0 z-50 flex w-[100dvw] max-w-2xl overflow-x-hidden flex-col xb-drawer-pop border-l border-border/60 xb-glass p-6 text-foreground shadow-2xl overflow-y-auto overscroll-contain [touch-action:pan-x_pan-y_pinch-zoom] [&>*]:min-w-0 transition-transform duration-200 ease-[cubic-bezier(0.22,1,0.36,1)]',
          className,
        )}
        {...props}
        onPointerDownOutside={(event) => {
          if (disableOverlayDismiss) event.preventDefault();
          onPointerDownOutside?.(event);
        }}
      >
        {children}
        <DialogPrimitive.Close
          className="absolute top-3 right-3 flex h-11 w-11 items-center justify-center rounded-full text-muted hover:bg-subtle hover:text-foreground transition-colors duration-150 cursor-pointer"
          aria-label={t('dialog.k001')}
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
  return <div className={cn('flex flex-col gap-1 pr-8 text-left', className)} {...props} />;
}

export function DialogTitle({
  className,
  ...props
}: ComponentPropsWithoutRef<typeof DialogPrimitive.Title>) {
  return (
    <DialogPrimitive.Title
      className={cn('text-base font-bold leading-snug text-foreground', className)}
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
