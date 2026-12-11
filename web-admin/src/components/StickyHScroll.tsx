import { useEffect, useRef, useState, type ReactNode } from 'react';

/**
 * Horizontally scrollable container with a second scrollbar pinned to the
 * bottom of the viewport while the content is on screen, so wide tables do
 * not require scrolling to the very bottom to reach the native scrollbar.
 * The pinned bar only appears when the content actually overflows.
 */
export function StickyHScroll({ children }: { children: ReactNode }) {
  const mainRef = useRef<HTMLDivElement>(null);
  const barRef = useRef<HTMLDivElement>(null);
  const [scrollWidth, setScrollWidth] = useState(0);
  const syncing = useRef(false);

  useEffect(() => {
    const main = mainRef.current;
    if (!main) return;
    const measure = () => setScrollWidth(main.scrollWidth);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(main);
    if (main.firstElementChild) observer.observe(main.firstElementChild);
    return () => observer.disconnect();
  }, []);

  const sync = (from: HTMLDivElement | null, to: HTMLDivElement | null) => {
    if (!from || !to || syncing.current) return;
    syncing.current = true;
    to.scrollLeft = from.scrollLeft;
    requestAnimationFrame(() => {
      syncing.current = false;
    });
  };

  const overflowing =
    scrollWidth > 0 && mainRef.current !== null
      ? scrollWidth > mainRef.current.clientWidth
      : false;

  return (
    <div className="relative">
      <div
        ref={mainRef}
        className="overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
        onScroll={() => sync(mainRef.current, barRef.current)}
      >
        {children}
      </div>
      {overflowing && (
        <div
          ref={barRef}
          className="sticky bottom-0 z-30 overflow-x-auto overflow-y-hidden bg-surface/90 backdrop-blur"
          onScroll={() => sync(barRef.current, mainRef.current)}
          aria-hidden="true"
        >
          <div style={{ width: scrollWidth, height: 1 }} />
        </div>
      )}
    </div>
  );
}
