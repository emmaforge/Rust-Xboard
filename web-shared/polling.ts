/**
 * M13: polling interval with visibility pause + error backoff.
 * React Query already skips interval refetches while the tab is hidden
 * (refetchIntervalInBackground defaults to false); this adds explicit
 * exponential-ish backoff on consecutive failures so a
 * down backend isn't hammered every few seconds from every open tab.
 */
export function pollingInterval(baseMs: number) {
  // R3 C-L6: never return false for a hidden tab — the interval
  // function is only re-evaluated after a fetch/observer update,
  // so false could stop polling for good. React Query's default
  // refetchIntervalInBackground=false already pauses hidden
  // refetches, and refetchOnWindowFocus catches up on return.
  return (query: { state: { status: string; fetchFailureCount: number } }): number | false => {
    if (query.state.status === 'error') {
      const failures = Math.min(query.state.fetchFailureCount, 5);
      return Math.min(baseMs * 2 ** failures, 120_000);
    }
    return baseMs;
  };
}
