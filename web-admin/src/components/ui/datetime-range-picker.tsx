import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { CalendarDays, ChevronLeft, ChevronRight } from 'lucide-react';
import { t } from '@/i18n';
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

const WEEKDAYS = ['Su', 'Mo', 'Tu', 'We', 'Th', 'Fr', 'Sa'];
const MONTH_TITLE = new Intl.DateTimeFormat('en-US', {
  month: 'long',
  year: 'numeric',
  timeZone: 'UTC',
});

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

/**
 * Datetime range picker copied from the original Xboard admin's coupon
 * validity field ("优惠券有效期"):
 *
 * - One trigger field showing "YYYY-MM-DD HH:mm:ss – YYYY-MM-DD HH:mm:ss".
 * - Popup with 快捷设置 presets (1周 / 2周 / 1个月 / 3个月 / 6个月 / 1年）,
 *   a dual-month calendar (single month on narrow screens), and
 *   开始时间 / 结束时间 inputs that can be typed or picked to the second.
 * - A preset is a validity duration: it keeps the current start time and
 *   computes the end as start + duration; the result stays editable.
 *
 * Values are unix seconds throughout, so saving and reopening the form
 * shows the exact same times (no date-only truncation).
 *
 * Adaptation note: the original is an Arco Design RangePicker, which this
 * panel does not depend on. The layout, presets, and behaviour are copied
 * from the original; the popup is re-implemented with the panel's own
 * components and rendered through a portal so it is not clipped by the
 * modal dialog. The footer time inputs accept seconds (HH:mm:ss) because
 * the original's own footer only shows HH:mm while its field keeps
 * seconds — typing seconds in the footer is what makes a saved value
 * round-trip exactly.
 *
 * Portal + Radix Dialog warning — read before touching the popup.
 * The coupon form lives inside a modal Radix Dialog, and the dialog
 * (a) sets `document.body.style.pointerEvents = "none"` while open
 * (only its own layer and overlay get `pointer-events: auto`), and
 * (b) traps focus inside its own DOM container. This popup is portaled
 * to `document.body`, i.e. outside the dialog's layer, so without the
 * `pointer-events-auto` class below it is completely unclickable:
 * clicks pass through to the dialog or the overlay beneath, and a click
 * landing on the overlay dismisses the whole coupon dialog — that is
 * the "flash crash" on calendar days and footer time inputs, and why
 * preset clicks did nothing (the click never reached the button).
 * Focus is a second, independent trap: moving focus into the popup's
 * time inputs is yanked back into the dialog by the focus trap, so the
 * native time picker can never open. That is fixed by the focus shield
 * in the effect below, NOT by Radix's `DismissableLayerBranch` /
 * `useFocusScopeBranch`: this repo installs two copies of those
 * packages (top-level focus-scope 1.3.2 / dismissable-layer 1.2.2 vs
 * the 1.3.1 / 1.2.1 that react-dialog itself resolves), so the branch
 * registrations silently land in the wrong context and do nothing.
 * Do not re-add those imports until the Radix versions are unified.
 * (Pointerdown-outside needs no handling here: Radix checks the React
 * tree, and this popup is inside the dialog's React tree, so a
 * pointerdown inside it is not an outside interaction.)
 */
export function DateTimeRangePicker({
  value,
  onChange,
  disabled,
}: {
  value: DateTimeRangeValue;
  onChange: (next: DateTimeRangeValue) => void;
  disabled?: boolean;
}) {
  const triggerRef = useRef<HTMLButtonElement>(null);
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState({ top: 0, left: 0, width: 632 });
  const [narrow, setNarrow] = useState(false);
  const [viewYear, setViewYear] = useState(() => beijingNowYearMonth().year);
  const [viewMonth, setViewMonth] = useState(() => beijingNowYearMonth().month);
  const [pendingEnd, setPendingEnd] = useState(false);
  const [draft, setDraft] = useState<FooterDraft>(() => draftFromValue(value));

  // Ref to the portaled popup root, used by the focus shield below.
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
    setNarrow(isNarrow);
    setPos({
      top: Math.min(rect.bottom + 6, Math.max(8, window.innerHeight - 480)),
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
    requestAnimationFrame(measure);
  };

  useEffect(() => {
    if (!open) return;
    measure();
    const onResize = () => measure();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpen(false);
    };
    // The dialog behind can scroll, and mobile browsers scroll a tapped
    // input into view when its native picker opens. Re-measure so the
    // fixed popup stays glued to its trigger instead of closing — closing
    // on any scroll is what made tapping a footer time input dismiss the
    // popup on phones. Only close when the trigger scrolled off-screen.
    let raf = 0;
    const onScroll = () => {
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
    window.addEventListener('resize', onResize);
    window.addEventListener('keydown', onKey);
    window.addEventListener('scroll', onScroll, true);
    // Focus shield (see the component doc comment): the modal dialog's
    // focus trap yanks focus out of this portaled popup on focusout /
    // focusin, so the footer time inputs can never take focus and the
    // native picker never opens. The trap listens on document (bubble
    // phase); stop focus moves that involve the popup at the document
    // capture phase so the trap never sees them. Only while the popup
    // is open, and only for moves touching the popup — focus moving
    // inside the dialog itself is untouched.
    const popupEl = popupRef.current;
    const onFocusInCapture = (e: FocusEvent) => {
      if (popupEl?.contains(e.target as Node)) e.stopPropagation();
    };
    const onFocusOutCapture = (e: FocusEvent) => {
      if (popupEl?.contains(e.relatedTarget as Node | null)) e.stopPropagation();
    };
    document.addEventListener('focusin', onFocusInCapture, true);
    document.addEventListener('focusout', onFocusOutCapture, true);
    return () => {
      cancelAnimationFrame(raf);
      window.removeEventListener('resize', onResize);
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('scroll', onScroll, true);
      document.removeEventListener('focusin', onFocusInCapture, true);
      document.removeEventListener('focusout', onFocusOutCapture, true);
    };
    // Measure once on open; value changes re-render in place.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open ]);

  // Keep the footer inputs in sync with the picked range (e.g. after a
  // preset click). Safe while typing: footer edits only commit when they
  // parse to a full moment, and a committed value formats back to the
  // same text the user typed.
  useEffect(() => {
    if (open) setDraft(draftFromValue(value));
  }, [value, open]);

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

  /** Footer date/time edits commit as soon as they parse to a full moment. */
  const commitFooter = (next: FooterDraft) => {
    setDraft(next);
    const start = combineDateTime(next.startDate, next.startTime);
    const end = combineDateTime(next.endDate, next.endTime);
    if (start === null && end === null) return;
    const nextStart = start ?? value.start;
    const nextEnd = end ?? value.end;
    if (nextStart === null || nextEnd === null) {
      onChange({ start: nextStart, end: nextEnd });
      return;
    }
    // Keep the range ordered; a footer edit that crosses the other end
    // pulls the other end along instead of silently discarding the edit.
    if (nextStart > nextEnd) {
      if (start !== null) onChange({ start: nextStart, end: nextStart });
      else onChange({ start: nextEnd, end: nextEnd });
      return;
    }
    onChange({ start: nextStart, end: nextEnd });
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

  const popup = open
    ? createPortal(
        <div ref={popupRef} className="pointer-events-auto">
          <div
            className="fixed inset-0 z-[70]"
            onMouseDown={() => setOpen(false)}
            aria-hidden="true"
          />
          <div
            role="dialog"
            aria-label={t('marketing.k142')}
            className="fixed z-[71] rounded-xl border border-border bg-surface p-4 text-foreground shadow-[var(--shadow-elevated)]"
            style={{ top: pos.top, left: pos.left, width: pos.width }}
            onMouseDown={(e) => e.stopPropagation()}
          >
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
                <div key={`${m.year}-${m.month}`} className="w-[296px] shrink-0">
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
                      {MONTH_TITLE.format(new Date(Date.UTC(m.year, m.month, 1)))}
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
                    {WEEKDAYS.map((d) => (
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

            {/* C15-P2-8 round15_picker_enter_guard: footer Enter must not submit enclosing form */}
            <div className="mt-4 flex flex-wrap items-end gap-2 border-t border-border pt-3">
              <div className="min-w-0 flex-1">
                <div className="mb-1 text-xs font-medium text-secondary">{t('marketing.k144')}</div>
                <div className="flex gap-1.5">
                  <input
                    type="date"
                    value={draft.startDate}
                    onChange={(e) => commitFooter({ ...draft, startDate: e.target.value })}
                    onBlur={() => setDraft(draftFromValue(value))}
                    onKeyDown={(e) => { if (e.key === "Enter") e.preventDefault(); }}
                    className="h-9 min-w-0 flex-1 rounded-md border border-border bg-surface px-2 text-xs text-foreground outline-none focus:border-brand"
                  />
                  <input
                    type="time"
                    step="1"
                    value={draft.startTime}
                    onChange={(e) => commitFooter({ ...draft, startTime: e.target.value })}
                    onBlur={() => setDraft(draftFromValue(value))}
                    onKeyDown={(e) => { if (e.key === "Enter") e.preventDefault(); }}
                    className="h-9 w-[104px] shrink-0 rounded-md border border-border bg-surface px-2 text-xs text-foreground outline-none focus:border-brand"
                  />
                </div>
              </div>
              <span className="pb-2 text-xs font-medium text-secondary">TO</span>
              <div className="min-w-0 flex-1">
                <div className="mb-1 text-xs font-medium text-secondary">{t('marketing.k145')}</div>
                <div className="flex gap-1.5">
                  <input
                    type="date"
                    value={draft.endDate}
                    onChange={(e) => commitFooter({ ...draft, endDate: e.target.value })}
                    onBlur={() => setDraft(draftFromValue(value))}
                    onKeyDown={(e) => { if (e.key === "Enter") e.preventDefault(); }}
                    className="h-9 min-w-0 flex-1 rounded-md border border-border bg-surface px-2 text-xs text-foreground outline-none focus:border-brand"
                  />
                  <input
                    type="time"
                    step="1"
                    value={draft.endTime}
                    onChange={(e) => commitFooter({ ...draft, endTime: e.target.value })}
                    onBlur={() => setDraft(draftFromValue(value))}
                    onKeyDown={(e) => { if (e.key === "Enter") e.preventDefault(); }}
                    className="h-9 w-[104px] shrink-0 rounded-md border border-border bg-surface px-2 text-xs text-foreground outline-none focus:border-brand"
                  />
                </div>
              </div>
            </div>
          </div>
        </div>,
        document.body,
      )
    : null;

  return (
    <>
      <button
        ref={triggerRef}
        type="button"
        disabled={disabled}
        onClick={() => (open ? setOpen(false) : openPicker())}
        className={cn(
          'flex h-10 w-full items-center gap-2 rounded-md border border-border bg-surface px-3 text-left text-sm text-foreground outline-none transition-colors focus:border-brand disabled:cursor-not-allowed disabled:opacity-50',
          !display && 'text-secondary',
        )}
      >
        <CalendarDays className="h-4 w-4 shrink-0 text-secondary" />
        <span className="truncate font-mono text-[13px]">
          {display || t('marketing.k153')}
        </span>
      </button>
      {popup}
    </>
  );
}
