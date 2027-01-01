import { useMutation } from '@tanstack/react-query';
import { useCallback, useRef } from 'react';
import { ApiRequestError } from '@/api/client';
import { useToast } from '@/providers/toast';

/** Lock a single action before React Query's pending state reaches the UI. */
export function useExclusiveMutation<V, R>(
  mutationFn: (vars: V) => Promise<R>,
  onSuccess: (result: R, vars: V) => void | Promise<unknown>,
  failure: (vars: V) => string,
) {
  const toast = useToast();
  const busy = useRef(false);
  const { isPending, mutate: submit } = useMutation({
    mutationFn,
    onSuccess,
    onError: (err, vars) => toast.error(err instanceof ApiRequestError ? err.message : failure(vars)),
    onSettled: () => { busy.current = false; },
  });
  const mutate = useCallback((vars: V) => {
    if (busy.current || isPending) return;
    busy.current = true;
    submit(vars);
  }, [isPending, submit]);
  const isBusy = useCallback(() => busy.current || isPending, [isPending]);
  return { isPending, isBusy, mutate };
}
