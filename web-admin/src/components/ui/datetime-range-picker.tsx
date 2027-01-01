import { Fragment, useEffect, useLayoutEffect, useRef, useState } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import { CalendarDays, ChevronLeft, ChevronRight, X } from 'lucide-react';
import { t, useLocale } from '@/i18n';
import { cn } from '@/lib/utils';
import {
  DATETIME_RANGE_PRESETS,
  applyPresetRange,
  combineDateTime,
  formatDatePart,
  formatDateTimeSec,
  formatTimeSec,
  startOfDaySec,
  timeOfDaySec,
} from '@/lib/datetime-range';

export interface DateTimeRangeValue {
  start: number | null;
  end: number | null;
}

const WEEKDAYS = {
  en: ['Su', 'Mo', 'Tu', 'We', 'Th', 'Fr', 'Sa'],
  zh: ['日', '一', '二', '三', '四', '五', '六'],
};
const MONTH_TITLE = Object.fromEntries(['en', 'zh'].map(locale => [
  locale, new Intl.DateTimeFormat(locale, { month: 'long', year: 'numeric', timeZone: 'UTC' }),
]));

// Round-14 C14-P2-8: the calendar is Beijing (UTC+8 fixed)
// end to end. Cells carry YMD parts + the Beijing day-start
// unix second; no browser-local Date ever feeds the Beijing
// day-boundary helpers (UTC+9..+14 clicks landed a day early).
const BJ_SEC = 8 * 3600;
function beijingYearMonth(sec: number): { year: number; month: number } {
  const d = new Date((sec + BJ_SEC) * 1000);
  return { year: d.getUTCFullYear(), month: d.getUTCMonth() };
}
function beijingNowYearMonth(): { year: number; month: number } {
  return beijingYearMonth(Math.floor(Date.now() / 1000));
}

interface MonthCell {
  key: string;
  day: number;
  dayStartSec: number;
  inMonth: boolean;
}

/** 6 x 7 calendar grid for one Beijing month; weeks start Sunday. */
function monthCells(year: number, month: number): MonthCell[] {
  const firstDow = new Date(Date.UTC(year, month, 1)).getUTCDay();
  const cells: MonthCell[] = [];
  for (let i = 0; i < 42; i++) {
    const d = new Date(Date.UTC(year, month, 1 - firstDow + i));
    cells.push({
      key: `${d.getUTCFullYear()}-${d.getUTCMonth()}-${d.getUTCDate()}`,
      day: d.getUTCDate(),
      dayStartSec: Math.floor(d.getTime() / 1000) - BJ_SEC,
      inMonth: d.getUTCMonth() === month,
    });
  }
  return cells;
}

interface FooterDraft {
  startDate: string;
  startTime: string;
  endDate: string;
  endTime: string;
}

function draftFromValue(value: DateTimeRangeValue): FooterDraft {
  return {
    startDate: formatDatePart(value.start),
    startTime: formatTimeSec(value.start),
    endDate: formatDatePart(value.end),
    endTime: formatTimeSec(value.end),
  };
}

// Use a nested Radix dialog so its portal owns focus, Escape and pointer events
// independently of the coupon editor. Values are always Beijing unix seconds.
export function DateTimeRangePicker({
  value,
  onChange,
  disabled,
}: {
  value: DateTimeRangeValue;
  onChange: (next: DateTimeRangeValue) => void;
  disabled?: boolean;
}) {
  const { locale } = useLocale();
  const triggerRef = useRef<HTMLButtonElement>(null);
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState({ top: 0, left: 0, width: 632 });
  const [narrow, setNarrow] = useState(false);
  const [viewYear, setViewYear] = useState(() => beijingNowYearMonth().year);
  const [viewMonth, setViewMonth] = useState(() => beijingNowYearMonth().month);
  const [pendingEnd, setPendingEnd] = useState(false);
  const [draft, setDraft] = useState<FooterDraft>(() => draftFromValue(value));

  const popupRef = useRef<HTMLDivElement>(null);

  const display =
    value.start !== null && value.end !== null
      ? `${formatDateTimeSec(value.start)} – ${formatDateTimeSec(value.end)}`
      : '';

  const measure = () => {
    const el = triggerRef.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const isNarrow = window.innerWidth < 680;
    const width = isNarrow ? Math.min(332, window.innerWidth - 16) : 632;
    const height = popupRef.current?.offsetHeight ?? 480;
    setNarrow(isNarrow);
    setPos({
      top: Math.max(8, Math.min(rect.bottom + 6, window.innerHeight - height - 8)),
      left: Math.max(8, Math.min(rect.left, window.innerWidth - width - 8)),
      width,
    });
  };

  const openPicker = () => {
    if (disabled) return;
    const anchor =
      value.start !== null ? beijingYearMonth(value.start) : beijingNowYearMonth();
    setViewYear(anchor.year);
    setViewMonth(anchor.month);
    setDraft(draftFromValue(value));
    setPendingEnd(value.start !== null && value.end === null);
    setOpen(true);
    measure();
  };

  // Capture before Radix's document handler while its nested layer registers.
  useLayoutEffect(() => {
    if (!open) return;
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      event.preventDefault();
      event.stopPropagation();
      setOpen(false);
    };
    window.addEventListener('keydown', closeOnEscape, true);
    return () => window.removeEventListener('keydown', closeOnEscape, true);
  }, [open]);

  useEffect(() => {
    if (!open) return;
    measure();
    const observer = new ResizeObserver(measure);
    if (popupRef.current) observer.observe(popupRef.current);
    // The dialog behind can scroll, and mobile browsers scroll a tapped
    // input into view when its native picker opens. Re-measure so the
    // fixed popup stays glued to its trigger instead of closing — closing
    // on any scroll is what made tapping a footer time input dismiss the
    // popup on phones. Only close when the trigger scrolled off-screen.
    let raf = 0;
    const onScroll = (event: Event) => {
      if (event.target instanceof Node && popupRef.current?.contains(event.target)) return;
      if (raf) return;
      raf = requestAnimationFrame(() => {
        raf = 0;
        const el = triggerRef.current;
        if (!el) return;
        const r = el.getBoundingClientRect();
        if (
          r.bottom < 0 ||
          r.top > window.innerHeight ||
          r.right < 0 ||
          r.left > window.innerWidth
        ) {
          setOpen(false);
          return;
        }
        measure();
      });
    };
    window.addEventListener('resize', measure);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(raf);
      window.removeEventListener('resize', measure);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [open]);

  const { start, end } = value;
  useEffect(() => {
    if (open) setDraft(draftFromValue({ start, end }));
  }, [start, end, open]);

  const shiftView = (delta: number) => {
    const base = new Date(Date.UTC(viewYear, viewMonth + delta, 1));
    setViewYear(base.getUTCFullYear());
    setViewMonth(base.getUTCMonth());
  };

  const applyRange = (start: number | null, end: number | null) => {
    if (start !== null && end !== null && end < start) {
      onChange({ start: end, end: start });
    } else {
      onChange({ start, end });
    }
  };

  const handleDayClick = (cell: MonthCell) => {
    const dayStart = cell.dayStartSec;
    if (pendingEnd && value.start !== null) {
      const startDay = startOfDaySec(value.start);
      const endTime = value.end !== null ? timeOfDaySec(value.end) : timeOfDaySec(value.start);
      if (dayStart >= startDay) {
        applyRange(value.start, dayStart + endTime);
      } else {
        // Clicked before the start: it becomes the new start and the old
        // start (keeping its own time) becomes the end.
        onChange({
          start: dayStart + timeOfDaySec(value.start),
          end: value.start,
        });
      }
      setPendingEnd(false);
      return;
    }
    const startTime = value.start !== null ? timeOfDaySec(value.start) : timeOfDaySec(Math.floor(Date.now() / 1000));
    onChange({ start: dayStart + startTime, end: null });
    setPendingEnd(true);
  };

  const handlePreset = (key: string) => {
    const preset = DATETIME_RANGE_PRESETS.find((p) => p.key === key);
    if (!preset) return;
    const next = applyPresetRange(value.start, preset);
    onChange(next);
    setPendingEnd(false);
    const anchor = beijingYearMonth(next.start);
    setViewYear(anchor.year);
    setViewMonth(anchor.month);
  };

  // When a boundary crosses the other one, keep the edited moment.
  const commitFooter = (side: 'start' | 'end', field: 'Date' | 'Time', text: string) => {
    const next = { ...draft, [`${side}${field}`]: text };
    setDraft(next);
    const moment = combineDateTime(next[`${side}Date`], next[`${side}Time`]);
    if (moment === null) return;
    const range = { ...value, [side]: moment };
    if (range.start !== null && range.end !== null && range.start > range.end) {
      range.start = range.end = moment;
    }
    setPendingEnd(range.start !== null && range.end === null);
    onChange(range);
  };

  const startDaySec = value.start !== null ? startOfDaySec(value.start) : null;
  const endDaySec = value.end !== null ? startOfDaySec(value.end) : null;
  const nextMonth = new Date(Date.UTC(viewYear, viewMonth + 1, 1));
  const months = narrow
    ? [{ year: viewYear, month: viewMonth }]
    : [
        { year: viewYear, month: viewMonth },
        { year: nextMonth.getUTCFullYear(), month: nextMonth.getUTCMonth() },
      ];

  return (
    <Dialog.Root open={open} onOpenChange={next => next ? openPicker() : setOpen(false)}>
      <Dialog.Trigger
        ref={triggerRef}
        disabled={disabled}
        className={cn(
          'flex h-10 w-full items-center gap-2 rounded-md border border-border bg-surface px-3 text-left text-sm text-foreground outline-none transition-colors focus:border-brand disabled:cursor-not-allowed disabled:opacity-50',
          !display && 'text-secondary',
        )}
      >
        <CalendarDays className="h-4 w-4 shrink-0 text-secondary" />
        <span className="sr-only">{t('marketing.k142')} </span>
        <span className="truncate font-mono text-[13px]">{display || t('marketing.k153')}</span>
      </Dialog.Trigger>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-[70] bg-black/20" />
        <Dialog.Content
          ref={popupRef}
          aria-label={t('marketing.k142')}
          aria-describedby={undefined}
          className="fixed z-[71] max-h-[calc(100dvh-1rem)] overflow-y-auto overscroll-contain rounded-xl border border-border bg-surface p-4 text-foreground shadow-[var(--shadow-elevated)]"
          style={pos}
        >
          <div className="mb-2 flex items-center justify-between">
            <Dialog.Title className="text-sm font-semibold">{t('marketing.k142')} · UTC+8</Dialog.Title>
            <Dialog.Close aria-label={t('common.close')} className="grid size-10 place-items-center rounded-lg hover:bg-subtle">
              <X className="size-4" />
            </Dialog.Close>
          </div>
          <div className="mb-3 flex flex-wrap items-center gap-2">
            <span className="text-xs font-semibold text-secondary">{t('marketing.k143')}</span>
            {DATETIME_RANGE_PRESETS.map((preset) => (
              <button
                key={preset.key}
                type="button"
                onClick={() => handlePreset(preset.key)}
                className="rounded-md bg-subtle px-2.5 py-1 text-xs font-medium text-foreground transition-colors hover:bg-brand-soft hover:text-brand"
              >
                {t(preset.labelKey)}
              </button>
            ))}
          </div>

          <div className={cn('flex gap-4', narrow && 'justify-center')}>
            {months.map((m, idx) => (
              <div key={`${m.year}-${m.month}`} className="min-w-0 flex-1">
                <div className="mb-2 flex items-center justify-between">
                  {idx === 0 ? (
                    <button
                      type="button"
                      aria-label={t('common.previousMonth')}
                      onClick={() => shiftView(-1)}
                      className="rounded-md p-1 text-secondary hover:bg-subtle hover:text-foreground"
                    >
                      <ChevronLeft className="h-4 w-4" />
                    </button>
                  ) : (
                    <span className="w-6" />
                  )}
                  <span className="text-sm font-semibold">
                    {MONTH_TITLE[locale].format(new Date(Date.UTC(m.year, m.month, 1)))}
                  </span>
                  {idx === months.length - 1 ? (
                    <button
                      type="button"
                      aria-label={t('common.nextMonth')}
                      onClick={() => shiftView(1)}
                      className="rounded-md p-1 text-secondary hover:bg-subtle hover:text-foreground"
                    >
                      <ChevronRight className="h-4 w-4" />
                    </button>
                  ) : (
                    <span className="w-6" />
                  )}
                </div>
                <div className="grid grid-cols-7 text-center text-xs font-medium text-secondary">
                  {WEEKDAYS[locale].map((d) => (
                    <span key={d} className="py-1">
                      {d}
                    </span>
                  ))}
                </div>
                <div className="grid grid-cols-7 text-center text-sm">
                  {monthCells(m.year, m.month).map((cell) => {
                    const isStart = startDaySec !== null && cell.dayStartSec === startDaySec;
                    const isEnd = endDaySec !== null && cell.dayStartSec === endDaySec;
                    const inRange =
                      startDaySec !== null &&
                      endDaySec !== null &&
                      cell.dayStartSec > startDaySec &&
                      cell.dayStartSec < endDaySec &&
                      !isStart &&
                      !isEnd;
                    return (
                      <button
                        key={cell.key}
                        type="button"
                        aria-label={formatDatePart(cell.dayStartSec)}
                        aria-pressed={isStart || isEnd}
                        onClick={() => handleDayClick(cell)}
                        className={cn(
                          'flex h-9 items-center justify-center rounded-md text-sm transition-colors',
                          !cell.inMonth && 'text-secondary/50',
                          isStart || isEnd
                            ? 'bg-brand font-semibold text-white'
                            : inRange
                              ? 'bg-brand-soft font-medium text-brand'
                              : 'hover:bg-subtle',
                        )}
                      >
                        {cell.day}
                      </button>
                    );
                  })}
                </div>
              </div>
            ))}
          </div>

          {/* Footer Enter must not submit the enclosing form. */}
          <div className="mt-4 flex flex-wrap items-end gap-2 border-t border-border pt-3">
            {(['start', 'end'] as const).map((side, idx) => (
              <Fragment key={side}>
                {idx === 1 && <span className="pb-2 text-xs font-medium text-secondary">TO</span>}
                <div className="min-w-0 flex-1">
                  <div className="mb-1 text-xs font-medium text-secondary">
                    {t(side === 'start' ? 'marketing.k144' : 'marketing.k145')}
                  </div>
                  <div className="flex gap-1.5">
                    {(['Date', 'Time'] as const).map(field => (
                      <input
                        key={field}
                        type={field.toLowerCase()}
                        aria-label={field === 'Date'
                          ? t(side === 'start' ? 'marketing.k139' : 'marketing.k140')
                          : t(side === 'start' ? 'marketing.k144' : 'marketing.k145')}
                        step={field === 'Time' ? 1 : undefined}
                        value={draft[`${side}${field}`]}
                        onChange={e => commitFooter(side, field, e.target.value)}
                        onBlur={() => setDraft(draftFromValue(value))}
                        onKeyDown={e => { if (e.key === 'Enter') e.preventDefault(); }}
                        className={cn(
                          'h-9 min-w-0 rounded-md border border-border bg-surface px-2 text-xs text-foreground outline-none focus:border-brand',
                          field === 'Date' ? 'flex-1' : 'w-[104px] shrink-0',
                        )}
                      />
                    ))}
                  </div>
                </div>
              </Fragment>
            ))}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
