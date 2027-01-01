// Combine a timeout with caller cancellation even on browsers without
// AbortSignal.any. Release the listener and timer on every exit path.
export async function fetchWithTimeout(
  input: RequestInfo | URL,
  init?: RequestInit,
  timeoutMs = 30_000,
): Promise<Response> {
  const caller = init?.signal ?? (input instanceof Request ? input.signal : undefined);
  const controller = new AbortController();
  const abort = () => controller.abort();
  const timer = window.setTimeout(abort, timeoutMs);
  try {
    if (caller?.aborted) abort();
    else caller?.addEventListener('abort', abort, { once: true });
    return await fetch(input, { ...init, signal: controller.signal });
  } finally {
    window.clearTimeout(timer);
    caller?.removeEventListener('abort', abort);
  }
}
