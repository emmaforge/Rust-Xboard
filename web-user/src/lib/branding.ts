const KEY = 'xb-branding';
export function cachedBranding(): { app_name?: string; logo?: string } {
  try {
    const parsed: unknown = JSON.parse(localStorage.getItem(KEY) || '{}');
    if (typeof parsed !== 'object' || parsed === null) return {};
    const rec = parsed as Record<string, unknown>;
    return {
      app_name: typeof rec.app_name === 'string' ? rec.app_name : undefined,
      logo: typeof rec.logo === 'string' ? rec.logo : undefined,
    };
  } catch {
    return {};
  }
}
export function cacheBranding(app_name?: string | null, logo?: string | null) {
  try {
    // Authoritative empty values clear the cache instead of keeping a
    // stale brand forever.
    if (!app_name?.trim() && !logo?.trim()) {
      localStorage.removeItem(KEY);
      return;
    }
    const next = { app_name: app_name?.trim() || undefined, logo: logo?.trim() || undefined };
    localStorage.setItem(KEY, JSON.stringify(next));
    if (next.app_name) document.title = next.app_name;
  } catch {
    // storage unavailable
  }
}
