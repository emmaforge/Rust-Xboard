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
export function cacheBranding(appName?: string | null, logo?: string | null, suffix = '') {
  const next = { app_name: appName?.trim() || undefined, logo: logo?.trim() || undefined };
  document.title = (next.app_name || 'Xboard') + suffix;
  try {
    if (!next.app_name && !next.logo) localStorage.removeItem(KEY);
    else localStorage.setItem(KEY, JSON.stringify(next));
  } catch {
    // A blocked cache must not prevent updating the page title.
  }
}
