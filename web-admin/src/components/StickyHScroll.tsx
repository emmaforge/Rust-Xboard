import { useEffect, useRef, useState, type ReactNode } from 'react';

/**
 * Horizontally scrollable container with a second scrollbar pinned to the
 * bottom of the viewport while the content is on screen, so wide tables do
 * not require scrolling to the very bottom to reach the native scrollbar.
 * The pinned bar only appears when the content actually overflows.
 *
 * Perf: on touch devices the pinned bar is skipped entirely — syncing a
 * second scroll container on every scroll frame forces extra layout/paint
 * and is a visible source of fast-fling jank on mobile, where swipe
 * scrolling needs no scrollbar. Desktop keeps the bar, synced through
 * passive native listeners (no React re-render per scroll event).
 */
export function StickyHScroll({ children }: { children: ReactNode }) {
  const mainRef = useRef<HTMLDivElement>(null);
  const barRef = useRef<HTMLDivElement>(null);
  const [scrollWidth, setScrollWidth] = useState(0);
  const [finePointer] = useState(
    () =>
      typeof window !== 'undefined' &&
      window.matchMedia('(hover: hover) and (pointer: fine)').matches,
  );

  useEffect(() => {
    if (!finePointer) return;
    const main = mainRef.current;
    if (!main) return;
    let raf = 0;
    const measure = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(() => {
        const w = main.scrollWidth;
        // Bail out unless the width really changed: ResizeObserver fires
        // during scroll-driven layout, and a setState per fire re-renders
        // the whole table subtree.
        setScrollWidth((prev) => (Math.abs(prev - w) > 1 ? w : prev));
      });
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(main);
    if (main.firstElementChild) observer.observe(main.firstElementChild);
    return () => {
      cancelAnimationFrame(raf);
      observer.disconnect();
    };
  }, [finePointer]);

  useEffect(() => {
    if (!finePointer) return;
    const main = mainRef.current;
    const bar = barRef.current;
    if (!main || !bar) return;
    let syncing = false;
    const sync = (from: HTMLDivElement, to: HTMLDivElement) => {
      if (syncing || Math.abs(to.scrollLeft - from.scrollLeft) < 0.5) return;
      syncing = true;
      to.scrollLeft = from.scrollLeft;
      requestAnimationFrame(() => {
        syncing = false;
      });
    };
    const onMain = () => sync(main, bar);
    const onBar = () => sync(bar, main);
    main.addEventListener('scroll', onMain, { passive: true });
    bar.addEventListener('scroll', onBar, { passive: true });
    return () => {
      main.removeEventListener('scroll', onMain);
      bar.removeEventListener('scroll', onBar);
    };
  }, [finePointer, scrollWidth]);

  const overflowing =
    finePointer &&
    scrollWidth > 0 &&
    mainRef.current !== null &&
    scrollWidth > mainRef.current.clientWidth;

  return (
    <div className="relative">
      <div
        ref={mainRef}
        className="overflow-x-auto overscroll-x-contain [scrollbar-width:none] [&::-webkit-scrollbar]:hidden [-webkit-overflow-scrolling:touch]"
      >
        {children}
      </div>
      {overflowing && (
        <div
          ref={barRef}
          className="sticky bottom-0 z-30 overflow-x-auto overflow-y-hidden bg-surface"
          aria-hidden="true"
        >
          <div style={{ width: scrollWidth, height: 1 }} />
        </div>
      )}
    </div>
  );
}
