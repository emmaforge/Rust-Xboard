interface Provider {
  ready(callback: () => void): void;
  execute(siteKey: string, options: { action: string }): Promise<string>;
}

// Reset and unmount settle pending callers immediately, even if the remote
// provider never calls ready() or its execute() promise never resolves.
export function startChallenge(provider: Provider, key: string, action: string) {
  let cancel: () => void;
  const result = new Promise<string | null>((resolve) => {
    let active = true;
    const finish = (value: string | null) => {
      if (!active) return;
      active = false;
      window.clearTimeout(timer);
      resolve(value);
    };
    cancel = () => finish(null);
    const timer = window.setTimeout(cancel, 15_000);
    let started = false;
    try {
      provider.ready(async () => {
        if (!active || started) return;
        started = true;
        try {
          finish(await provider.execute(key, { action }));
        } catch {
          finish(null);
        }
      });
    } catch {
      cancel();
    }
  });
  return { result, cancel: cancel! };
}
