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
  const step = progress ? PROGRESS_STEPS[progress] : undefined;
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
          body: tag ? { tag } : {},
        }),
      ),
    onSuccess: (result) => {
      toast.success(t('updates.k022', { v0: result.tag ?? t('updates.k009') }));
      setConfirmUpdate(false);
      invalidate();
    },
    onError: (err) => {
      toast.error(errorMessage(err, t('updates.k010')));
      setConfirmUpdate(false);
    },
  });

  const rollbackMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/update/rollback', {
          params: { path: adminPathParams() },
        }),
      ),
    onSuccess: (result) => {
      toast.success(t('updates.k023', { v0: result.tag ?? t('updates.k011') }));
      setConfirmRollback(false);
      invalidate();
    },
    onError: (err) => {
      toast.error(errorMessage(err, t('updates.k012')));
      setConfirmRollback(false);
    },
  });

  const info: UpdateInfo | undefined = checkQuery.data;
  const status: UpdateStatus | undefined = statusQuery.data;
  const isActive =
    status !== undefined && ACTIVE_STATES.has(status.state as string);
  const canUpdate =
    info?.configured === true &&
    info.update_available === true &&
    !isActive &&
    !executeMutation.isPending;
  const canRollback =
    (status?.backup_path !== null &&
      status?.backup_path !== undefined &&
      status.backup_path !== '') ||
    status?.state === 'applied' ||
    status?.state === 'failed';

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

  return (
    <div className="space-y-6">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold">{t('updates.k013')}</h1>
          <p className="mt-1 text-sm text-muted">
            {t('updates.k049')}
          </p>
        </div>
        <Button
          type="button"
          variant="outline"
          disabled={checkQuery.isFetching || manualChecking}
          onClick={() => void manualCheck()}
        >
          <RefreshCw className="h-4 w-4" />
          {checkQuery.isFetching || manualChecking
            ? t('updates.k014')
            : t('updates.k015')}
        </Button>
      </div>

      {checkQuery.isPending ? (
        <p className="text-sm text-muted">{t('themes.k011')}</p>
      ) : checkQuery.isError ? (
        <p className="text-sm text-danger">
          {t('updates.k048', { v0: errorMessage(checkQuery.error, t('updates.k016')) })}
        </p>
      ) : info ? (
        <div className="space-y-4">
          <div className="rounded-xl border border-border bg-surface p-4">
            <div className="flex flex-wrap items-center gap-x-6 gap-y-2 text-sm">
              <span>
                {t('updates.k047')}<span className="font-medium">{info.current_version}</span>
              </span>
              {info.configured ? (
                <span>
                  {t('updates.k046')}
                  <span className="font-medium">{info.channel ?? '—'}</span>
                </span>
              ) : (
                <span className="text-warning">
                  {t('updates.k045')}
                </span>
              )}
              {info.signing_configured ? (
                <span className="inline-flex items-center gap-1 text-success">
                  <ShieldCheck className="h-4 w-4" />
                  {t('updates.k044')}
                </span>
              ) : (
                <span className="inline-flex items-center gap-1 text-warning">
                  <AlertTriangle className="h-4 w-4" />
                  {t('updates.k043')}
                </span>
              )}
              {info.from_cache && (
                <span className="text-muted">{t('updates.k017')}</span>
              )}
              {info.check_error && (
                <span className="text-warning">{t('updates.k042', { v0: info.check_error })}</span>
              )}
            </div>

            {info.latest_version ? (
              <div className="mt-4 space-y-2 border-t border-border pt-4">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-sm">
                    {t('updates.k041')}
                    <span className="font-medium">{info.latest_version}</span>
                  </span>
                  {info.prerelease && (
                    <span className="rounded bg-warning/10 px-2 py-0.5 text-xs text-warning">
                      {t('updates.k040')}
                    </span>
                  )}
                  {info.update_available ? (
                    <span className="rounded bg-success/10 px-2 py-0.5 text-xs text-success">
                      {t('updates.k039')}
                    </span>
                  ) : (
                    <span className="rounded bg-subtle px-2 py-0.5 text-xs text-secondary">
                      {t('updates.k038')}
                    </span>
                  )}
                  {info.release_url && (
                    <a
                      className="text-xs text-brand underline"
                      href={info.release_url}
                      target="_blank"
                      rel="noreferrer"
                    >
                      {t('updates.k037')}
                    </a>
                  )}
                </div>
                {info.asset_name && (
                  <p className="text-xs text-muted">
                    {t('updates.k036', { v0: info.asset_name })}
                  </p>
                )}
                {info.release_notes && (
                  <p className="whitespace-pre-wrap break-words text-sm text-secondary">
                    {info.release_notes}
                  </p>
                )}
                {info.published_at && (
                  <p className="text-xs text-muted">
                    {t('updates.k035', { v0: info.published_at })}
                  </p>
                )}
              </div>
            ) : (
              <p className="mt-4 border-t border-border pt-4 text-sm text-muted">
                {t('updates.k034')}
              </p>
            )}

            <div className="mt-4 flex flex-wrap gap-2">
              {confirmUpdate ? (
                <>
                  <Button
                    type="button"
                    disabled={!canUpdate}
                    onClick={() =>
                      executeMutation.mutate(info.latest_version ?? undefined)
                    }
                  >
                    <Download className="h-4 w-4" />
                    {executeMutation.isPending
                      ? t('updates.k018')
                      : t('updates.k019')}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    onClick={() => setConfirmUpdate(false)}
                  >
                    {t('users.k091')}
                  </Button>
                </>
              ) : (
                <Button
                  type="button"
                  disabled={!canUpdate}
                  onClick={() => setConfirmUpdate(true)}
                >
                  <Download className="h-4 w-4" />
                  {t('updates.k033', { v0: info.latest_version ?? t('updates.k009') })}
                </Button>
              )}
              {confirmRollback ? (
                <>
                  <Button
                    type="button"
                    variant="outline"
                    disabled={!canRollback || rollbackMutation.isPending || isActive}
                    onClick={() => rollbackMutation.mutate()}
                  >
                    <RotateCcw className="h-4 w-4" />
                    {rollbackMutation.isPending ? t('updates.k018') : t('updates.k020')}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    onClick={() => setConfirmRollback(false)}
                  >
                    {t('users.k091')}
                  </Button>
                </>
              ) : (
                <Button
                  type="button"
                  variant="outline"
                  disabled={!canRollback || rollbackMutation.isPending || isActive}
                  onClick={() => setConfirmRollback(true)}
                >
                  <RotateCcw className="h-4 w-4" />
                  {t('updates.k032')}
                </Button>
              )}
            </div>
            {!info.configured && (
              <p className="mt-3 text-xs text-muted">
                {t('updates.k031')}
              </p>
            )}
          </div>

          <div className="rounded-xl border border-border bg-surface p-4">
            <h2 className="font-medium">
              {t('updates.k050')}
              {isActive && (
                <span className="ml-2 text-xs text-muted">{t('updates.k021')}</span>
              )}
            </h2>
            {statusQuery.isPending ? (
              <p className="mt-2 text-sm text-muted">{t('themes.k011')}</p>
            ) : statusQuery.isError ? (
              <p className="mt-2 text-sm text-danger">
                {t('updates.k030', { v0: errorMessage(statusQuery.error, t('updates.k016')) })}
              </p>
            ) : status ? (
              <div className="mt-2 space-y-1.5 text-sm">
                <p>
                  {t('updates.k029')}<span className="font-medium">{stateLabel(status.state)}</span>
                  {status.target_version && (
                    <span className="text-secondary">
                      {t('updates.k028', { v0: status.target_version })}
                    </span>
                  )}
                </p>
                {progress ? (
                  <div className="pt-1">
                    <div className="flex items-center justify-between text-xs text-muted">
                      <span>{progress.label}</span>
                      <span>{progress.percent}%</span>
                    </div>
                    <div className="mt-1.5 h-2 overflow-hidden rounded-full bg-subtle">
                      <div
                        className="h-full rounded-full bg-brand transition-all duration-500"
                        style={{ width: `${progress.percent}%` }}
                      />
                    </div>
                  </div>
                ) : (
                  status.progress && (
                    <p>{t('updates.k027', { v0: status.progress })}</p>
                  )
                )}
                {status.backup_path && (
                  <p className="break-all">{t('updates.k026', { v0: status.backup_path })}</p>
                )}
                {status.updated_at && <p>{t('updates.k025', { v0: status.updated_at })}</p>}
                {status.error && (
                  <div className="mt-3 rounded-lg border border-danger/40 bg-danger/5 p-3">
                    <p className="flex items-center gap-1.5 font-medium text-danger">
                      <AlertTriangle className="h-4 w-4" />
                      {t('updates.k024')}
                    </p>
                    <p className="mt-1 whitespace-pre-wrap break-words text-sm text-secondary">
                      {status.error}
                    </p>
                  </div>
                )}
              </div>
            ) : null}
          </div>
        </div>
      ) : null}
    </div>
  );
}
