import type { ReactNode } from 'react';
import { cacheBranding, cachedBranding } from '@/lib/branding';
import { useEffect, useState } from 'react';
import { TopControls } from './TopControls';
import './LoginShell.css';

/// localStorage key for the login-page background image URL. The URL
/// comes from the async guest config, so on a fresh render the page
/// would otherwise show only the gradient until the config arrives and
/// the image downloads — a visible flash on every refresh. Caching the
/// last known URL lets the first paint show the photo immediately;
/// the browser's HTTP cache makes the repeat download near-instant.
/// First visit (no cache) is covered by the backend stylesheet linked
/// in `index.html`, which starts the download during HTML parse.
const BACKGROUND_CACHE_KEY = 'xboard.loginBackgroundUrl';
const BACKGROUND_CACHE_KEY_MOBILE = 'xboard.loginBackgroundUrlMobile';

/// Viewport breakpoint that counts as "mobile" for the login
/// background. Must match the `@media(max-width:900px)` breakpoint in
/// `LoginShell.css` (login layout) and the backend first-paint
/// stylesheet, so the photo never disagrees between layers.
const MOBILE_BREAKPOINT = '(max-width: 900px)';

/// Only an http(s) link is accepted. Any other value (relative path,
/// data: URL, empty) is ignored — the page keeps only the gradient.
/// Quotes are stripped so the value cannot break out of the inline
/// `url("…")`.
function sanitizeBackgroundUrl(raw: string | null | undefined): string | null {
  const u = raw?.trim();
  // L23: strip backslashes too (CSS escape breakout), reject controls.
  return u && /^https?:\/\//i.test(u) && !/[\u0000-\u001f\u007f]/.test(u)
    ? u.replace(/["\\]/g, '')
    : null;
}

function readCachedBackgroundUrl(key: string): string | null {
  try {
    return sanitizeBackgroundUrl(window.localStorage.getItem(key));
  } catch {
    return null;
  }
}

/// How long the login form may wait for the background photo before
/// giving up and showing the gradient instead. A slow or dead image
/// host must never block login.
const BACKGROUND_PRELOAD_TIMEOUT_MS = 3000;

/// 'wait' — background unknown or still preloading: solid page-base
/// color, no content, never the gradient. 'image' — photo ready, form
/// appears together with it. 'gradient' — no photo configured, or the
/// preload failed / timed out.
type BgPhase = 'wait' | 'image' | 'gradient';

export function LoginShell({ children, logo, description, appName, background, backgroundMobile, loading, configReady }: {
  children: ReactNode;
  logo?: string | null;
  description?: string | null;
  appName?: string | null;
  /// Login-page background image URL from the `frontend_background_url`
  /// setting. Empty/absent means no photo — only the gradient stays.
  background?: string | null;
  /// Mobile login-page background image URL from the
  /// `frontend_background_url_mobile` setting. Empty/absent means
  /// "use the PC URL"; when both are empty only the gradient stays.
  backgroundMobile?: string | null;
  /// True while the guest config is still loading. While loading, the
  /// brand and footer render empty (no name at all) so the page never
  /// flashes the 'Xboard' fallback before the real values arrive.
  /// Only once loading finishes and a value is genuinely empty does
  /// the brand fall back to 'Xboard'.
  loading?: boolean;
  /// True once the guest config has loaded successfully. While the
  /// config is loading — or if the request failed — `background` is
  /// undefined, which means "not known yet", not "empty": the cache
  /// must not be cleared and no fallback decision may be taken yet.
  configReady?: boolean;
}) {
  const brandName = appName?.trim() || (!configReady && cachedBranding().app_name) || (loading ? '' : 'Xboard');
  useEffect(() => {
    if (configReady) cacheBranding(appName, logo);
  }, [configReady, appName, logo]);
  // Footer is the site description verbatim — no "© {year}" prefix, no
  // site name, no concatenation. Empty (or still loading) renders
  // nothing: no fallback to the name or to 'Xboard'.
  const footerText = loading ? '' : (description ?? '');
  // The server stylesheet starts the first download before React mounts.
  const [isMobile, setIsMobile] = useState(
    () => typeof window !== 'undefined' && window.matchMedia(MOBILE_BREAKPOINT).matches,
  );
  useEffect(() => {
    const mq = window.matchMedia(MOBILE_BREAKPOINT);
    const onChange = () => setIsMobile(mq.matches);
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, []);

  const [cache] = useState(() => ({
    pc: readCachedBackgroundUrl(BACKGROUND_CACHE_KEY),
    mobile: readCachedBackgroundUrl(BACKGROUND_CACHE_KEY_MOBILE),
  }));
  const pc = configReady ? sanitizeBackgroundUrl(background) : cache.pc;
  const mobile = configReady ? sanitizeBackgroundUrl(backgroundMobile) : cache.mobile;
  const url = isMobile ? mobile ?? pc : pc ?? mobile;
  const [displayedUrl, setDisplayedUrl] = useState<string | null>(null);
  const [phase, setPhase] = useState<BgPhase>('wait');

  useEffect(() => {
    if (!configReady) return;
    for (const [key, value] of [
      [BACKGROUND_CACHE_KEY, pc],
      [BACKGROUND_CACHE_KEY_MOBILE, mobile],
    ] as const) {
      try {
        if (value) localStorage.setItem(key, value);
        else localStorage.removeItem(key);
      } catch {
        // Preloading still works when storage is unavailable.
      }
    }
  }, [configReady, pc, mobile]);

  // Each target owns its timer and image callbacks. Changing viewport or
  // leaving this screen invalidates even a late completion for the same URL.
  useEffect(() => {
    if (!url) {
      setDisplayedUrl(null);
      if (configReady || !loading) setPhase('gradient');
      return;
    }
    if (url === displayedUrl) {
      setPhase('image');
      return;
    }
    if (!configReady && !loading && !displayedUrl) setPhase('gradient');
    const img = new Image();
    let active = true;
    const clear = () => {
      active = false;
      window.clearTimeout(timer);
      img.onload = img.onerror = null;
    };
    const finish = (ok: boolean) => {
      if (!active) return;
      clear();
      if (ok) setDisplayedUrl(url);
      setPhase(ok ? 'image' : 'gradient');
    };
    const timer = window.setTimeout(() => finish(false), BACKGROUND_PRELOAD_TIMEOUT_MS);
    img.onload = () => finish(true);
    img.onerror = () => finish(false);
    img.src = url;
    return clear;
  }, [url, displayedUrl, configReady, loading]);

  // Hard cap on the wait phase: a hung guest-config request must not
  // leave a blank page forever.
  useEffect(() => {
    if (phase !== 'wait') return;
    const timer = window.setTimeout(() => setPhase('gradient'), 4000);
    return () => window.clearTimeout(timer);
  }, [phase]);

  // While the background is unknown or still preloading, render only
  // the solid page-base color (`.login-stage` without the gradient
  // class): no gradient, no form — the form appears together with the
  // photo once it is ready.
  if (phase === 'wait') {
    return <div className="login-stage" aria-hidden="true" />;
  }

  return (
    <div className={`login-stage${phase === 'gradient' ? ' login-stage--gradient' : ''}`}>
      {/* Custom background photo only; without one the page keeps its
          gradient. The old built-in art (.login-plane decoration
          included) is gone — no default photo anymore. */}
      {phase === 'image' && displayedUrl ? (
        <div
          className="login-background"
          style={{ backgroundImage: `url("${displayedUrl}")` }}
          aria-hidden="true"
        />
      ) : null}
      <header className="login-header">
        <div className="login-brand">
          {/* Empty logo = no icon at all, only the site name text — the
              hardcoded `<i>` placeholder used to draw the blue orbit mark
              here even when no logo was set. With no icon element the
              flex gap contributes nothing, so the name sits flush left. */}
          {logo?.trim() && (/^https:\/\//i.test(logo.trim()) || (logo.trim().startsWith('/') && !logo.trim().startsWith('//'))) ? <img src={logo.trim()} alt="" referrerPolicy="no-referrer" /> : null}{brandName}
        </div>
        <TopControls />
      </header>
      <main className="login-layout">
        <section className="login-card">{children}</section>
      </main>
      {/* Footer shows the site description exactly as saved, at all
          widths. While loading, or when the description is empty, it
          renders nothing. */}
      <footer className="login-footer">
        {footerText}
      </footer>
    </div>
  );
}
