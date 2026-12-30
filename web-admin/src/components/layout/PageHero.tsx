import type { ReactNode } from 'react';

/**
 * PageHero — the restructured page scaffold (2026-12-17).
 * Every admin page now opens with a real masthead block instead of a
 * small title row: oversized title on the left, actions underneath,
 * and a separated stat rail on the right carrying a live count.
 * Restrained palette only: paper surface, hairlines, one green accent.
 */
export function PageHero({
  title,
  description,
  actions,
  statValue,
  statLabel,
}: {
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  statValue?: ReactNode;
  statLabel?: ReactNode;
}) {
  return (
    <section className="overflow-hidden rounded-[1.25rem] border border-border bg-surface">
      <div className={statValue !== undefined ? "grid lg:grid-cols-[minmax(0,1fr)_216px]" : "grid"}>
        <div className="p-5 sm:p-6">
          <div className="mb-3 h-1 w-10 rounded-full bg-brand" aria-hidden="true" />
          <h1 className="text-[26px] leading-[1.2] font-[750] tracking-[-0.02em] text-foreground">
            {title}
          </h1>
          {description ? (
            <p className="mt-2 max-w-2xl text-sm leading-relaxed text-secondary">
              {description}
            </p>
          ) : null}
          {actions ? <div className="mt-4 flex flex-wrap items-center gap-2.5">{actions}</div> : null}
        </div>
        {statValue !== undefined ? (
          <aside className="xb-hero-stat xb-hero-rail flex flex-col justify-center border-t border-border px-5 py-4 sm:px-6 lg:border-t-0 lg:border-l">
            <span className="font-display text-[28px] leading-none font-[750] tracking-[-0.03em] tabular-nums">
              {statValue}
            </span>
            {statLabel ? (
              <span className="xb-hero-stat-label mt-2 text-[13px] font-semibold">{statLabel}</span>
            ) : null}
          </aside>
        ) : null}
      </div>
    </section>
  );
}
