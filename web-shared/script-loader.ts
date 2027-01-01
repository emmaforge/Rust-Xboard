// Share in-flight requests and release both event handlers on every exit.
// Only forget the matching attempt so a late event cannot evict its retry.
const scripts = new Map<string, Promise<void>>();

export function loadScript(src: string, ready: () => boolean): Promise<void> {
  const cached = scripts.get(src);
  if (cached) return cached;
  const promise = new Promise<void>((resolve, reject) => {
    const existing = document.querySelector<HTMLScriptElement>(`script[src="${src}"]`);
    if (existing && (existing.dataset.xboardLoaded === '1' || ready())) {
      resolve();
      return;
    }
    const tag = existing ?? document.createElement('script');
    function finish(error?: Error) {
      window.clearTimeout(timer);
      tag.removeEventListener('load', onLoad);
      tag.removeEventListener('error', onError);
      if (error) {
        tag.remove();
        reject(error);
      } else {
        tag.dataset.xboardLoaded = '1';
        resolve();
      }
    }
    const onLoad = () => finish();
    const onError = () => finish(new Error('Failed to load verification script'));
    const timer = window.setTimeout(
      () => finish(new Error('Verification script timed out')), 15_000,
    );
    tag.addEventListener('load', onLoad);
    tag.addEventListener('error', onError);
    if (!existing) {
      try {
        tag.src = src;
        tag.async = tag.defer = true;
        document.head.appendChild(tag);
      } catch {
        onError();
      }
    }
  });
  scripts.set(src, promise);
  void promise.catch(() => {
    if (scripts.get(src) === promise) scripts.delete(src);
  });
  return promise;
}

// A load event alone does not guarantee successful script execution.
export function forgetScript(src: string): void {
  scripts.delete(src);
  document.querySelector<HTMLScriptElement>(`script[src="${src}"]`)?.remove();
}
