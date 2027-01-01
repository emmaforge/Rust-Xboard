import { useEffect, useRef, useState } from 'react';

const focusableSelector =
  'a[href], button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]';

export function useMobileDrawer() {
  const [open, setOpen] = useState(false);
  const dialogRef = useRef<HTMLElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (!open) return;
    const dialog = dialogRef.current;
    const trigger = triggerRef.current;
    if (!dialog) return;
    const desktop = window.matchMedia('(min-width: 64rem)');
    const closeOnDesktop = () => { if (desktop.matches) setOpen(false); };
    const tabStops = () => Array.from(dialog.querySelectorAll<HTMLElement>(focusableSelector))
      .filter(el => el.tabIndex >= 0 && el.getClientRects().length > 0);
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        setOpen(false);
      } else if (e.key === 'Tab') {
        const stops = tabStops();
        const first = stops[0];
        const last = stops[stops.length - 1];
        const focus = document.activeElement;
        if (!first || !last) {
          e.preventDefault();
          dialog.focus();
        } else if (!stops.some(el => el === focus) || (e.shiftKey ? focus === first : focus === last)) {
          e.preventDefault();
          (e.shiftKey ? last : first).focus();
        }
      }
    };
    const previous = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    document.addEventListener('keydown', onKey);
    desktop.addEventListener('change', closeOnDesktop);
    closeOnDesktop();
    if (!desktop.matches) (tabStops()[0] ?? dialog).focus({ preventScroll: true });
    return () => {
      desktop.removeEventListener('change', closeOnDesktop);
      document.removeEventListener('keydown', onKey);
      document.body.style.overflow = previous;
      if (trigger?.getClientRects().length) trigger.focus({ preventScroll: true });
    };
  }, [open]);
  return { open, setOpen, dialogRef, triggerRef };
}
