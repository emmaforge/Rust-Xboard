import { useCallback, useRef } from 'react';

// Acquire synchronously, before React Query can render its pending state.
export function useWriteLock() {
  const writing = useRef(false);
  const runWrite = useCallback(async (write: () => Promise<unknown> | undefined) => {
    if (writing.current) return;
    writing.current = true;
    try { await write(); }
    catch { /* Each mutation reports its own failure. */ }
    finally { writing.current = false; }
  }, []);
  return { writing, runWrite };
}
