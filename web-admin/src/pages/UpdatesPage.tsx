import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  AlertTriangle,
  Download,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
} from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  unwrapEnvelope,
  type Schemas,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

type UpdateInfo = Schemas['UpdateInfo'];
type UpdateStatus = Schemas['UpdateStatusResponse'];

const ACTIVE_STATES: ReadonlySet<string> = new Set([
  'checking',
  'downloading',
  'verifying',
  'staged',
  'applying',
]);

// States where something is actually in flight and the status can change.
// R-L28 (revised): 'staged' is NOT here, but it still polls (see
// refetchInterval below) — during execute, staged is a transient state
// the detached updater passes through on its way to applied, so stopping
// polling there would freeze the page at "staged" and miss completion.
// The 10-minute cap keeps a genuinely idle staged release (downloaded,
// never applied) from polling forever.
const POLLING_STATES: ReadonlySet<string> = new Set([
  'checking',
  'downloading',
  'verifying',
  'applying',
]);

// Progress step ids written by the detached updater CLI into the shared
// state file's detail field (surfaced as status.progress), mapped to a
// bar percentage + i18n label. Unknown progress text is shown verbatim
// (older CLIs wrote free-form detail).
const PROGRESS_STEPS: Record<string, { percent: number; labelKey: string }> = {
  downloading: { percent: 15, labelKey: 'updates.k051' },
  verifying: { percent: 30, labelKey: 'updates.k052' },
  backing_up_db: { percent: 45, labelKey: 'updates.k053' },
  snapshotting: { percent: 55, labelKey: 'updates.k054' },
  swapping: { percent: 70, labelKey: 'updates.k055' },
  migrating: { percent: 80, labelKey: 'updates.k056' },
  restarting: { percent: 90, labelKey: 'updates.k057' },
  health_check: { percent: 95, labelKey: 'updates.k058' },
  rolling_back: { percent: 70, labelKey: 'updates.k059' },
};

function progressView(
  state: string,
  progress: string | null | undefined,
): { percent: number; label: string } | null {
  if (state === 'applied') {
    return { percent: 100, label: t('updates.k060') };
  }
  if (!ACTIVE_STATES.has(state)) return null;
  const step = progress && Object.hasOwn(PROGRESS_STEPS, progress) ? PROGRESS_STEPS[progress] : undefined;
  if (step) return { percent: step.percent, label: t(step.labelKey) };
  // No (or unknown) step id yet: fall back to a state-based estimate and
  // show any free-form progress text as-is.
  const fallbackPercent =
    state === 'downloading'
      ? 15
      : state === 'verifying'
        ? 30
        : state === 'staged'
          ? 35
          : state === 'applying'
            ? 50
            : 5;
  return { percent: fallbackPercent, label: progress ?? stateLabel(state) };
}

function stateLabel(state: string): string {
  switch (state) {
    case 'idle':
      return t('updates.k001');
    case 'checking':
      return t('updates.k002');
    case 'downloading':
      return t('updates.k003');
    case 'verifying':
      return t('updates.k004');
    case 'staged':
      return t('updates.k005');
    case 'applying':
      return t('updates.k006');
    case 'applied':
      return t('orders.k004');
    case 'failed':
      return t('updates.k007');
    case 'rolled_back':
      return t('updates.k008');
    default:
      return state;
  }
}

function errorMessage(err: unknown, fallback: string): string {
  return err instanceof ApiRequestError ? err.message : fallback;
}

export function UpdatesPage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [confirmUpdate, setConfirmUpdate] = useState(false);
  const [confirmRollback, setConfirmRollback] = useState(false);
  // H12 step-up credentials (sent once, cleared on submit; never stored).
  const [stepUpPassword, setStepUpPassword] = useState('');
  const [stepUpCode, setStepUpCode] = useState('');
  const [manualChecking, setManualChecking] = useState(false);
  // First time the polled status was seen as 'staged' (epoch ms); caps
  // staged polling at 10 minutes. Cleared when the state leaves staged.
  const stagedSinceRef = useRef<number | null>(null);

  const checkQuery = useQuery({
    queryKey: ['admin', 'updates', 'check'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/update/check', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const statusQuery = useQuery({
    queryKey: ['admin', 'updates', 'status'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/update/status', {
          params: { path: adminPathParams() },
        }),
      ),
    // Live polling while an update (or rollback) is running. 'staged'
    // also polls (transient during execute — must keep watching for
    // applied), capped at 10 minutes from first sight so an idle staged
    // release does not poll forever.
    refetchInterval: (query) => {
      const state = query.state.data?.state;
      if (state === 'staged') {
        const now = Date.now();
        if (stagedSinceRef.current === null) stagedSinceRef.current = now;
        return now - stagedSinceRef.current < 10 * 60_000 ? 2000 : false;
      }
      stagedSinceRef.current = null;
      return state !== undefined && POLLING_STATES.has(state) ? 2000 : false;
    },
  });

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'updates'] });
  };

  // Manual check bypasses the backend's 24 h cache (force=true) so a
  // just-published release shows up immediately; the initial page load
  // above still uses the cached check.
  const manualCheck = async () => {
    setManualChecking(true);
    try {
      const data = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/update/check', {
          params: { path: adminPathParams(), query: { force: true } },
        }),
      );
      queryClient.setQueryData(['admin', 'updates', 'check'], data);
    } catch (err) {
      toast.error(errorMessage(err, t('updates.k016')));
    } finally {
      setManualChecking(false);
    }
  };

  const executeMutation = useMutation({
    mutationFn: async (tag?: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/update/execute', {
          params: { path: adminPathParams() },
          body: {
            ...(tag ? { tag } : {}),
            password: stepUpPassword,
            ...(stepUpCode.trim() ? { code: stepUpCode.trim() } : {}),
          },
        }),
      ),
    onSuccess: (result) => {
      toast.success(t('updates.k022', { v0: result.tag ?? t('updates.k009') }));
      setStepUpPassword('');
      setStepUpCode('');
      setConfirmUpdate(false);
      invalidate();
    },
    onError: (err) => {
      toast.error(errorMessage(err, t('updates.k010')));
      // R3 C-L10: clear step-up secrets on failure too, not only
      // on success — reopening the confirm must not resurrect them.
      setStepUpPassword('');
      setStepUpCode('');
      setConfirmUpdate(false);
    },
  });

  const rollbackMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/update/rollback', {
          params: { path: adminPathParams() },
          body: {
            password: stepUpPassword,
            ...(stepUpCode.trim() ? { code: stepUpCode.trim() } : {}),
          },
        }),
      ),
    onSuccess: (result) => {
      toast.success(t('updates.k023', { v0: result.tag ?? t('updates.k011') }));
      setStepUpPassword('');
      setStepUpCode('');
      setConfirmRollback(false);
      invalidate();
    },
    onError: (err) => {
      toast.error(errorMessage(err, t('updates.k012')));
      setStepUpPassword('');
      setStepUpCode('');
      setConfirmRollback(false);
    },
  });

  const info: UpdateInfo | undefined = checkQuery.data;
  const status: UpdateStatus | undefined = statusQuery.data;
  const isActive =
    status !== undefined && ACTIVE_STATES.has(status.state as string);
  // Round-8 C8-P1-3: update and rollback are mutually exclusive
  // in the UI (either pending disables both; opening one confirm
  // closes the other).
  const anyMutationPending = executeMutation.isPending || rollbackMutation.isPending;
  const canUpdate =
    info?.configured === true &&
    info.update_available === true &&
    !isActive &&
    !anyMutationPending;
  const canRollback =
    !anyMutationPending &&
    !isActive &&
    ((status?.backup_path !== null &&
      status?.backup_path !== undefined &&
      status.backup_path !== '') ||
      status?.state === 'applied' ||
      status?.state === 'failed');

  // Auto-refresh on update completion: when the polled state transitions
  // from in-flight to applied, toast, re-check, and reload the page so the
  // browser picks up the new frontend assets. First mount only records
  // the state (no toast/reload for an update that finished earlier), but
  // if we mount already-applied while the check still claims an update is
  // available, invalidate the check once so it re-reads the new version.
  const prevStateRef = useRef<string | undefined>(undefined);
  const mountCheckInvalidatedRef = useRef(false);
  const reloadScheduledRef = useRef(false);
  const statusState = status?.state as string | undefined;
  const updateAvailable = info?.update_available;
  useEffect(() => {
    if (statusState === undefined) return;
    const prev = prevStateRef.current;
    if (prev === undefined || prev === statusState) {
      prevStateRef.current = statusState;
      if (
        statusState === 'applied' &&
        updateAvailable === true &&
        !mountCheckInvalidatedRef.current
      ) {
        mountCheckInvalidatedRef.current = true;
        void queryClient.invalidateQueries({
          queryKey: ['admin', 'updates', 'check'],
        });
      }
      return;
    }
    prevStateRef.current = statusState;
    if (!POLLING_STATES.has(prev) && !ACTIVE_STATES.has(prev)) return;
    if (statusState === 'applied') {
      toast.success(t('updates.k060'));
      void queryClient.invalidateQueries({ queryKey: ['admin', 'updates'] });
      if (!reloadScheduledRef.current) {
        reloadScheduledRef.current = true;
        window.setTimeout(() => window.location.reload(), 2500);
      }
    } else if (statusState === 'failed' || statusState === 'rolled_back') {
      toast.error(stateLabel(statusState));
      void queryClient.invalidateQueries({ queryKey: ['admin', 'updates'] });
    }
  }, [statusState, updateAvailable, queryClient, toast]);

  const progress = status
    ? progressView(status.state as string, status.progress)
    : null;

  // Derived display values for the release timeline (loaded data only).
  const timelineSteps = [
    { id: 'downloading', label: t('updates.k051') },
    { id: 'verifying', label: t('updates.k052') },
    { id: 'backing_up_db', label: t('updates.k053') },
    { id: 'snapshotting', label: t('updates.k054') },
    { id: 'swapping', label: t('updates.k055') },
    { id: 'migrating', label: t('updates.k056') },
    { id: 'restarting', label: t('updates.k057') },
    { id: 'health_check', label: t('updates.k058') },
  ].map((step) => ({
    ...step,
    percent: PROGRESS_STEPS[step.id]?.percent ?? 0,
    reached: progress !== null && progress.percent >= (PROGRESS_STEPS[step.id]?.percent ?? 0),
  }));

  return (
    <div className="space-y-6">
      <PageHero
        title={t('updates.k013')}
        description={t('updates.k049')}
        statValue={info?.current_version ?? '—'}
        statLabel={t('updates.k047')}
        actions={
          <Button
            type="button"
            variant="outline"
            disabled={checkQuery.isFetching || manualChecking}
            onClick={() => void manualCheck()}
          >
            <RefreshCw className="h-4 w-4" />
            {checkQuery.isFetching || manualChecking ? t('updates.k014') : t('updates.k015')}
          </Button>
        }
      />

      {checkQuery.isPending ? (
        <p className="rounded-[1.75rem] border border-border bg-surface p-6 text-base font-medium text-secondary">
          {t('themes.k011')}
        </p>
      ) : checkQuery.isError ? (
        <p className="rounded-[1.75rem] border border-danger/40 bg-surface p-6 text-base font-semibold text-danger">
          {t('updates.k048', { v0: errorMessage(checkQuery.error, t('updates.k016')) })}
        </p>
      ) : info ? (
        <div className="grid items-start gap-6 xl:grid-cols-[minmax(0,1fr)_400px]">
          {/* Release panel: version journey, notes, actions */}
          <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
            <div className="p-6 sm:p-8">
              <div className="flex flex-wrap items-center gap-x-8 gap-y-5">
                <div>
                  <p className="text-sm font-semibold text-secondary">{t('updates.k047')}</p>
                  <p className="mt-1 font-display text-4xl font-[750] tracking-[-0.03em] text-foreground tabular-nums">
                    {info.current_version}
                  </p>
                </div>
                {info.latest_version ? (
                  <>
                    <span className="hidden h-px min-w-10 flex-1 bg-border sm:block" aria-hidden="true" />
                    <div>
                      <p className="text-sm font-semibold text-secondary">{t('updates.k041')}</p>
                      <p className="mt-1 font-display text-4xl font-[750] tracking-[-0.03em] text-brand tabular-nums">
                        {info.latest_version}
                      </p>
                    </div>
                  </>
                ) : null}
              </div>

              <div className="mt-6 flex flex-wrap items-center gap-2.5">
                {info.latest_version && info.prerelease && (
                  <span className="inline-flex min-h-8 items-center rounded-full bg-warning/10 px-3 py-1 text-[13px] font-bold text-warning">
                    {t('updates.k040')}
                  </span>
                )}
                {info.latest_version &&
                  (info.update_available ? (
                    <span className="inline-flex min-h-8 items-center rounded-full bg-brand-soft px-3 py-1 text-[13px] font-bold text-brand">
                      {t('updates.k039')}
                    </span>
                  ) : (
                    <span className="inline-flex min-h-8 items-center rounded-full bg-subtle px-3 py-1 text-[13px] font-bold text-secondary">
                      {t('updates.k038')}
                    </span>
                  ))}
                {info.signing_configured ? (
                  <span className="inline-flex min-h-8 items-center gap-1.5 rounded-full bg-brand-soft px-3 py-1 text-[13px] font-bold text-brand">
                    <ShieldCheck className="h-4 w-4" />
                    {t('updates.k044')}
                  </span>
                ) : (
                  <span className="inline-flex min-h-8 items-center gap-1.5 rounded-full bg-warning/10 px-3 py-1 text-[13px] font-bold text-warning">
                    <AlertTriangle className="h-4 w-4" />
                    {t('updates.k043')}
                  </span>
                )}
                {/^https:\/\//i.test(info.release_url ?? '') && (
                  <a
                    className="inline-flex min-h-11 items-center px-2 text-sm font-semibold text-brand underline underline-offset-4"
                    href={info.release_url ?? undefined}
                    target="_blank"
                    rel="noopener noreferrer"
                  >
                    {t('updates.k037')}
                  </a>
                )}
              </div>
            </div>

            <dl className="border-t border-border">
              <div className="flex flex-wrap items-baseline justify-between gap-x-6 gap-y-1 border-b border-border px-6 py-4 sm:px-8">
                <dt className="text-sm font-semibold text-secondary">{t('updates.k046')}</dt>
                <dd className="text-[15px] font-semibold text-foreground">
                  {info.configured ? (
                    (info.channel ?? '—')
                  ) : (
                    <span className="text-warning">{t('updates.k045')}</span>
                  )}
                </dd>
              </div>
              {info.from_cache && (
                <div className="border-b border-border px-6 py-4 text-[15px] font-medium text-secondary sm:px-8">
                  {t('updates.k017')}
                </div>
              )}
              {info.check_error && (
                <div className="border-b border-border px-6 py-4 text-[15px] font-semibold text-warning sm:px-8">
                  {t('updates.k042', { v0: info.check_error })}
                </div>
              )}
              {info.asset_name && (
                <div className="border-b border-border px-6 py-4 font-mono text-sm font-medium break-all text-secondary sm:px-8">
                  {t('updates.k036', { v0: info.asset_name })}
                </div>
              )}
              {info.published_at && (
                <div className="border-b border-border px-6 py-4 text-sm font-medium text-secondary tabular-nums sm:px-8">
                  {t('updates.k035', { v0: info.published_at })}
                </div>
              )}
            </dl>

            <div className="p-6 sm:p-8">
              {info.latest_version ? (
                info.release_notes ? (
                  <div className="rounded-2xl bg-subtle/60 p-5 sm:p-6">
                    <p className="text-[15px] leading-relaxed whitespace-pre-wrap break-words text-foreground">
                      {info.release_notes}
                    </p>
                  </div>
                ) : null
              ) : (
                <p className="text-base font-medium text-secondary">{t('updates.k034')}</p>
              )}

              {(confirmUpdate || confirmRollback) && (
                <div className="mt-6 grid gap-3 sm:grid-cols-2">
                  <p className="text-sm font-semibold text-secondary sm:col-span-2">
                    {t('updates.k061')}
                  </p>
                  <input
                    type="password"
                    autoComplete="current-password"
                    value={stepUpPassword}
                    onChange={(e) => setStepUpPassword(e.target.value)}
                    placeholder={t('updates.k062')}
                    className="rounded-xl border border-border bg-background px-4 py-2.5 text-[15px]"
                  />
                  <input
                    type="text"
                    inputMode="numeric"
                    autoComplete="one-time-code"
                    value={stepUpCode}
                    onChange={(e) => setStepUpCode(e.target.value)}
                    placeholder={t('updates.k063')}
                    className="rounded-xl border border-border bg-background px-4 py-2.5 text-[15px]"
                  />
                </div>
              )}
              <div className="mt-6 flex flex-wrap gap-2.5">
                {confirmUpdate ? (
                  <>
                    <Button
                      type="button"
                      disabled={!canUpdate || !stepUpPassword}
                      onClick={() => executeMutation.mutate(info.latest_version ?? undefined)}
                    >
                      <Download className="h-4 w-4" />
                      {executeMutation.isPending ? t('updates.k018') : t('updates.k019')}
                    </Button>
                    <Button type="button" variant="outline" disabled={executeMutation.isPending} onClick={() => { setConfirmUpdate(false); setStepUpPassword(''); setStepUpCode(''); }}>
                      {t('users.k091')}
                    </Button>
                  </>
                ) : (
                  <Button type="button" disabled={!canUpdate} onClick={() => { setConfirmRollback(false); setConfirmUpdate(true); }}>
                    <Download className="h-4 w-4" />
                    {t('updates.k033', { v0: info.latest_version ?? t('updates.k009') })}
                  </Button>
                )}
                {confirmRollback ? (
                  <>
                    <Button
                      type="button"
                      variant="outline"
                      disabled={!canRollback || rollbackMutation.isPending || isActive || !stepUpPassword}
                      onClick={() => rollbackMutation.mutate()}
                    >
                      <RotateCcw className="h-4 w-4" />
                      {rollbackMutation.isPending ? t('updates.k018') : t('updates.k020')}
                    </Button>
                    <Button
                      type="button"
                      variant="outline"
                      disabled={rollbackMutation.isPending}
                      onClick={() => { setConfirmRollback(false); setStepUpPassword(''); setStepUpCode(''); }}
                    >
                      {t('users.k091')}
                    </Button>
                  </>
                ) : (
                  <Button
                    type="button"
                    variant="outline"
                    disabled={!canRollback || rollbackMutation.isPending || isActive}
                    onClick={() => { setConfirmUpdate(false); setConfirmRollback(true); }}
                  >
                    <RotateCcw className="h-4 w-4" />
                    {t('updates.k032')}
                  </Button>
                )}
              </div>
              {!info.configured && (
                <p className="mt-4 text-sm leading-relaxed font-medium text-secondary">
                  {t('updates.k031')}
                </p>
              )}
            </div>
          </section>

          {/* Release timeline rail */}
          <aside className="xb-soft-panel overflow-hidden rounded-[1.25rem]">
            <div className="p-5 sm:p-7">
              <div className="mb-4 h-1 w-12 rounded-full bg-brand" aria-hidden="true" />
              <h2 className="text-lg font-bold">
                {t('updates.k050')}
                {isActive && (
                  <span className="ml-2 text-sm font-medium opacity-70">{t('updates.k021')}</span>
                )}
              </h2>
              {statusQuery.isPending ? (
                <p className="mt-4 text-[15px] font-medium opacity-75">{t('themes.k011')}</p>
              ) : statusQuery.isError ? (
                <p className="mt-4 text-[15px] font-semibold text-danger-bright">
                  {t('updates.k030', { v0: errorMessage(statusQuery.error, t('updates.k016')) })}
                </p>
              ) : status ? (
                <div className="mt-4">
                  <p className="text-sm font-semibold opacity-70">{t('updates.k029')}</p>
                  <p className="mt-1 font-display text-3xl font-[750] tracking-[-0.02em]">
                    {stateLabel(status.state)}
                    {status.target_version && (
                      <span className="ml-2 align-middle text-base font-semibold opacity-75 tabular-nums">
                        {t('updates.k028', { v0: status.target_version })}
                      </span>
                    )}
                  </p>

                  {progress ? (
                    <div className="mt-6">
                      <div className="flex items-center justify-between gap-4 text-sm font-semibold">
                        <span>{progress.label}</span>
                        <span className="tabular-nums">{progress.percent}%</span>
                      </div>
                      <div className="mt-2.5 h-2.5 overflow-hidden rounded-full bg-white/15">
                        <div
                          className="h-full rounded-full bg-success-bright transition-all duration-500"
                          style={{ width: `${progress.percent}%` }}
                        />
                      </div>
                    </div>
                  ) : (
                    status.progress && (
                      <p className="mt-5 text-[15px] font-medium opacity-85">
                        {t('updates.k027', { v0: status.progress })}
                      </p>
                    )
                  )}

                  <ol className="mt-7 space-y-0">
                    {timelineSteps.map((step, index) => (
                      <li key={step.id} className="relative flex gap-4 pb-5 last:pb-0">
                        {index < timelineSteps.length - 1 && (
                          <span
                            className={
                              step.reached
                                ? 'absolute top-4 left-[7px] h-full w-0.5 bg-success-bright/70'
                                : 'absolute top-4 left-[7px] h-full w-0.5 bg-white/15'
                            }
                            aria-hidden="true"
                          />
                        )}
                        <span
                          className={
                            step.reached
                              ? 'relative mt-1 h-4 w-4 shrink-0 rounded-full border-2 border-success-bright bg-success-bright'
                              : 'relative mt-1 h-4 w-4 shrink-0 rounded-full border-2 border-white/35 bg-transparent'
                          }
                          aria-hidden="true"
                        />
                        <div className="flex min-w-0 flex-1 items-baseline justify-between gap-4">
                          <span
                            className={
                              step.reached
                                ? 'text-[15px] font-semibold'
                                : 'text-[15px] font-medium opacity-60'
                            }
                          >
                            {step.label}
                          </span>
                          <span className="text-sm font-medium opacity-60 tabular-nums">
                            {step.percent}%
                          </span>
                        </div>
                      </li>
                    ))}
                  </ol>

                  {(status.backup_path || status.updated_at) && (
                    <div className="mt-7 space-y-3 border-t border-white/15 pt-5 text-sm leading-relaxed font-medium opacity-85">
                      {status.backup_path && (
                        <p className="font-mono break-all">
                          {t('updates.k026', { v0: status.backup_path })}
                        </p>
                      )}
                      {status.updated_at && (
                        <p className="tabular-nums">{t('updates.k025', { v0: status.updated_at })}</p>
                      )}
                    </div>
                  )}
                  {status.migration_unknown_accepted && (
                    <div className="mt-6 rounded-2xl border border-warning/40 bg-warning/10 p-4">
                      <p className="text-[15px] leading-relaxed font-medium">
                        {t('updates.k064')}
                      </p>
                    </div>
                  )}
                  {status.migration_unknown_legacy_dropin && (
                    <div className="mt-6 rounded-2xl border border-warning/40 bg-warning/10 p-4">
                      <p className="text-[15px] leading-relaxed font-medium">
                        {t('updates.k065')}
                      </p>
                    </div>
                  )}
                  {status.multi_instance_detected && (
                    <div className="mt-6 rounded-2xl border border-danger/40 bg-danger/10 p-4">
                      <p className="text-[15px] leading-relaxed font-medium">
                        {t('updates.k066')}
                      </p>
                    </div>
                  )}
                  {status.polkit_rule_stale && (
                    <div className="mt-6 rounded-2xl border border-warning/40 bg-warning/10 p-4">
                      <p className="text-[15px] leading-relaxed font-medium">
                        {t('updates.k067')}
                      </p>
                      <p className="mt-2 font-mono text-xs break-all opacity-80">
                        {status.polkit_rule_stale}
                      </p>
                    </div>
                  )}
                  {status.error && (
                    <div className="mt-6 rounded-2xl border border-danger/40 bg-danger/10 p-4">
                      <p className="flex items-center gap-1.5 text-[15px] font-bold text-danger-bright">
                        <AlertTriangle className="h-4 w-4" />
                        {t('updates.k024')}
                      </p>
                      <p className="mt-2 text-sm leading-relaxed whitespace-pre-wrap break-words opacity-90">
                        {status.error}
                      </p>
                    </div>
                  )}
                </div>
              ) : null}
            </div>
          </aside>
        </div>
      ) : null}
    </div>
  );
}
