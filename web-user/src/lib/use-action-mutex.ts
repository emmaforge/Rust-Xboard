import { useLayoutEffect, useRef, useState } from 'react';

/**
 * Round-14 C14-P2-6 generic action mutex (`useActionMutex`),
 * Round-15 C15-P1-1 identity fix (`round15_stable_mutex_handle`).
 *
 * One authoritative pending set per resource group: every
 * mutation registers its pending state under its own id,
 * `pending` is "any registered action in flight", and entry
 * points guard / disable from that single value. Child
 * components register under their own id and cleanup
 * unregisters ONLY their own entry.
 *
 * C15-P1-1: the handle returned here is created ONCE in a ref
 * and its identity NEVER changes across renders -- including
 * when `pending` flips. The previous shape returned a fresh
 * object literal every render, so every consumer effect with
 * `[mutex]` deps cleaned up (unregister -> setState -> render)
 * and re-registered on every render: an unbounded
 * unregister/re-register loop for the whole pending window.
 * `pending` is a getter over the live id set; the owning
 * component still re-renders on set changes via useState.
 * Do NOT "fix" this by memoizing on pending: flipping
 * pending would change identity and replay the oscillation.
 */
export interface ActionMutex {
  /** Any registered action in flight (live getter). */
  readonly pending: boolean;
  /** Latest pending for stable callbacks / event handlers.
   *  Maintained ONLY by register() (never written in render). */
  pendingRef: { current: boolean };
  /** Register/unregister one action's pending state by id. */
  register: (id: string, isPending: boolean) => void;
}

export function useActionMutex(): ActionMutex {
  const [, setIds] = useState<ReadonlySet<string>>(() => new Set());
  const handleRef = useRef<ActionMutex | null>(null);
  if (handleRef.current === null) {
    const idsRef: { current: ReadonlySet<string> } = { current: new Set() };
    const pendingRef = { current: false };
    const register = (id: string, isPending: boolean) => {
      const cur = idsRef.current;
      if (isPending === cur.has(id)) return;
      const next = new Set(cur);
      if (isPending) next.add(id);
      else next.delete(id);
      idsRef.current = next;
      pendingRef.current = next.size > 0;
      setIds(next);
    };
    handleRef.current = {
      get pending() {
        return idsRef.current.size > 0;
      },
      pendingRef,
      register,
    };
  }
  return handleRef.current;
}

/**
 * Register a list of pending flags (mutations declared in a
 * stable order on the page) into the mutex. One call per page
 * group; ids are positional within the group -- if the list
 * shrinks, stale positional ids are unregistered
 * (`round15_mutex_positional_shrink`). Registration runs in a
 * layout effect so there is no painted frame where a flipped
 * flag is not yet reflected in the mutex
 * (`round15_mutex_layout_register`).
 */
export function useMutexPendingList(
  mutex: ActionMutex,
  group: string,
  flags: readonly boolean[],
): boolean {
  const key = flags.map((f) => (f ? '1' : '0')).join('');
  const prevLenRef = useRef(0);
  useLayoutEffect(() => {
    flags.forEach((flag, i) => mutex.register(`${group}:${i}`, flag));
    for (let i = flags.length; i < prevLenRef.current; i += 1) {
      mutex.register(`${group}:${i}`, false);
    }
    prevLenRef.current = flags.length;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mutex, group, key]);
  useLayoutEffect(
    () => () => {
      for (let i = 0; i < prevLenRef.current; i += 1) {
        mutex.register(`${group}:${i}`, false);
      }
    },
    [mutex, group],
  );
  // Synchronous derivation for render freshness; pendingRef is
  // maintained by register() in the layout effect above, never
  // written during render (C15-P1-1 companion).
  return mutex.pending || flags.some(Boolean);
}

/** Child-component registration: cleanup removes only `id`. */
export function useMutexPending(
  mutex: ActionMutex,
  id: string,
  isPending: boolean,
): void {
  useLayoutEffect(() => {
    mutex.register(id, isPending);
    return () => mutex.register(id, false);
  }, [mutex, id, isPending]);
}
