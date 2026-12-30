import type { ReactNode } from 'react';
import { cacheBranding, cachedBranding } from '@/lib/branding';
import { useCallback, useEffect, useRef, useState } from 'react';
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
  // Empty/blank names fall back to the default brand so the header and
  // footer never render blank — but only after loading finishes. While
  // loading, `undefined` means "not known yet", not "empty".
  const brandName = appName?.trim() ? appName : (cachedBranding().app_name || (loading ? '' : 'Xboard'));
  useEffect(() => {
    if (configReady) cacheBranding(appName, logo);
  }, [configReady, appName, logo]);
  // Footer is the site description verbatim — no "© {year}" prefix, no
  // site name, no concatenation. Empty (or still loading) renders
  // nothing: no fallback to the name or to 'Xboard'.
  const footerText = loading ? '' : (description ?? '');
  // Background photo. The URL comes from the async guest config, so
  // the first paint would otherwise show only the gradient until the
  // config arrives and the image downloads — a visible flash on every
  // refresh. Three layers prevent that:
  //  1. `web-user/index.html` links a tiny backend stylesheet that
  //     sets the photo during HTML parse, so the download starts
  //     before any JS runs.
  //  2. The last known URL is cached in localStorage and preloaded
  //     on mount, so repeat visits never wait for the config.
  //  3. The login form waits for the preload (max 3 s): while the
  //     photo is unknown or still loading, the page is a solid
  //     page-base color with no content — never the gradient. The
  //     form appears together with the photo once it is ready; on
  //     error or timeout the page falls back to the gradient and the
  //     form shows normally, so a slow or dead image host can never
  //     block login. `new Image()` is an off-DOM preload only — no
  //     <img> is ever inserted into the document, so a dead link
  //     cannot show a broken icon. Only an http(s) link is accepted;
  //     quotes are stripped so the value cannot break out of the
  //     inline `url("…")`.
  // Device detection (live): `matchMedia` + change listener, so a
  // resize or orientation change across the 900px breakpoint
  // re-evaluates which photo applies instead of sticking to the
  // load-time choice.
  const [isMobile, setIsMobile] = useState(
    () => typeof window !== 'undefined' && window.matchMedia(MOBILE_BREAKPOINT).matches,
  );
  useEffect(() => {
    const mq = window.matchMedia(MOBILE_BREAKPOINT);
    const onChange = () => setIsMobile(mq.matches);
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, []);

  // Effective background URL: the device-specific URL wins, the other
  // one is the fallback; both empty means no photo. Applied to both
  // the server value (guest config) and the cached value
  // (localStorage, one key per device) so the two layers always agree.
  const serverPcUrl = sanitizeBackgroundUrl(background);
  const serverMobileUrl = sanitizeBackgroundUrl(backgroundMobile);
  const serverBgUrl = isMobile
    ? (serverMobileUrl ?? serverPcUrl)
    : (serverPcUrl ?? serverMobileUrl);
  const [cachedPcUrl, setCachedPcUrl] = useState<string | null>(() => readCachedBackgroundUrl(BACKGROUND_CACHE_KEY));
  const [cachedMobileUrl, setCachedMobileUrl] = useState<string | null>(() => readCachedBackgroundUrl(BACKGROUND_CACHE_KEY_MOBILE));
  const cachedBgUrl = isMobile
    ? (cachedMobileUrl ?? cachedPcUrl)
    : (cachedPcUrl ?? cachedMobileUrl);
  const [displayedUrl, setDisplayedUrl] = useState<string | null>(null);
  const [phase, setPhase] = useState<BgPhase>('wait');
  const preloadingRef = useRef<string | null>(null);
  const preloadTimerRef = useRef<number | null>(null);

  const startPreload = useCallback((url: string) => {
    if (url === displayedUrl || preloadingRef.current === url) return;
    if (preloadTimerRef.current !== null) {
      window.clearTimeout(preloadTimerRef.current);
      preloadTimerRef.current = null;
    }
    preloadingRef.current = url;
    const img = new Image();
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled || preloadingRef.current !== url) return;
      settled = true;
      preloadingRef.current = null;
      if (preloadTimerRef.current !== null) {
        window.clearTimeout(preloadTimerRef.current);
        preloadTimerRef.current = null;
      }
      if (ok) {
        setDisplayedUrl(url);
        setPhase('image');
      } else {
        setPhase('gradient');
      }
    };
    preloadTimerRef.current = window.setTimeout(
      () => finish(false),
      BACKGROUND_PRELOAD_TIMEOUT_MS,
    );
    img.onload = () => finish(true);
    img.onerror = () => finish(false);
    img.src = url;
  }, [displayedUrl]);

  // Preload the cached URL immediately on mount (repeat visit).
  useEffect(() => {
    if (cachedBgUrl) startPreload(cachedBgUrl);
    // Mount-only: the config effect below handles server updates.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Once the config has loaded it is authoritative: a new URL is
  // preloaded (the old photo keeps showing meanwhile), an empty value
  // clears the cache and falls back to the gradient. While the config
  // is loading — or if it failed — the cache is left untouched. Each
  // raw URL (PC / mobile) syncs to its own cache key; the effective
  // URL is derived from the pair, so a later device flip needs no
  // re-fetch of the config — the effect re-runs on the derived
  // `serverBgUrl` and preloads the other device's photo.
  useEffect(() => {
    if (!configReady) return;
    if (serverPcUrl || serverMobileUrl) {
      if (serverPcUrl !== cachedPcUrl) {
        try {
          if (serverPcUrl) window.localStorage.setItem(BACKGROUND_CACHE_KEY, serverPcUrl);
          else window.localStorage.removeItem(BACKGROUND_CACHE_KEY);
        } catch {
          // Storage unavailable (e.g. private mode): the photo still
          // renders from the server value once preloaded.
        }
        setCachedPcUrl(serverPcUrl);
      }
      if (serverMobileUrl !== cachedMobileUrl) {
        try {
          if (serverMobileUrl) window.localStorage.setItem(BACKGROUND_CACHE_KEY_MOBILE, serverMobileUrl);
          else window.localStorage.removeItem(BACKGROUND_CACHE_KEY_MOBILE);
        } catch {
          // Storage unavailable (e.g. private mode): the photo still
          // renders from the server value once preloaded.
        }
        setCachedMobileUrl(serverMobileUrl);
      }
      if (serverBgUrl) startPreload(serverBgUrl);
    } else {
      preloadingRef.current = null;
      if (preloadTimerRef.current !== null) {
        window.clearTimeout(preloadTimerRef.current);
        preloadTimerRef.current = null;
      }
      if (cachedPcUrl || cachedMobileUrl) {
        try {
          window.localStorage.removeItem(BACKGROUND_CACHE_KEY);
          window.localStorage.removeItem(BACKGROUND_CACHE_KEY_MOBILE);
        } catch {
          // Ignore storage errors.
        }
        setCachedPcUrl(null);
        setCachedMobileUrl(null);
      }
      setPhase('gradient');
    }
  }, [configReady, serverPcUrl, serverMobileUrl, serverBgUrl, cachedPcUrl, cachedMobileUrl, startPreload]);

  // Config settled without data (request failed): keep showing the
  // cached photo if we have one, otherwise fall back to the gradient.
  // The login form must never wait on a failed config fetch.
  useEffect(() => {
    if (loading || configReady) return;
    if (displayedUrl) setPhase('image');
    else setPhase('gradient');
  }, [loading, configReady, displayedUrl]);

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
