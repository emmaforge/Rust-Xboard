import {
  forwardRef,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from 'react';
import {
  RECAPTCHA_V2_SCRIPT_URL,
  TURNSTILE_SCRIPT_URL,
  recaptchaV3ScriptUrl,
  type CaptchaType,
  type ResolvedCaptchaConfig,
} from '@/lib/captcha';
import { useI18n } from '@/providers/i18n';

/**
 * Human-verification widget for web-user.
 *
 * Renders nothing when captcha is disabled (`is_captcha !== 1` in the guest
 * config). When enabled it renders the widget for the configured
 * `captcha_type`:
 *   - `turnstile`    → Cloudflare Turnstile checkbox widget
 *   - `recaptcha`    → Google reCAPTCHA v2 checkbox widget
 *   - `recaptcha-v3` → invisible; no widget is shown, `getToken()` executes
 *                       a fresh challenge on demand (Google renders its own
 *                       badge).
 *
 * Usage (RegisterPage / ForgotPasswordPage):
 *   const captchaRef = useRef<CaptchaWidgetHandle>(null);
 *   const token = await captchaRef.current?.getToken();
 *   // if enabled && !token → toast `auth.captchaRequired` and abort
 *   // send the token with `captchaRequestFields(type, token)`
 *   // reset the widget in the mutation's onSettled — tokens are single-use.
 *
 * Token expiry / failure never dead-ends the user: an expired token clears
 * the stored value and resets the visible widget so it can be solved again,
 * and a script-load failure shows a retry button.
 */

declare global {
  interface Window {
    turnstile?: {
      render(
        container: string | HTMLElement,
        options: {
          sitekey: string;
          theme?: 'light' | 'dark' | 'auto';
          size?: 'normal' | 'compact' | 'flexible';
          callback?: (token: string) => void;
          'expired-callback'?: () => void;
          'error-callback'?: () => void;
        },
      ): string;
      reset(widgetId?: string): void;
      remove(widgetId?: string): void;
    };
    grecaptcha?: {
      render(
        container: string | HTMLElement,
        options: {
          sitekey: string;
          theme?: 'light' | 'dark';
          size?: 'normal' | 'compact' | 'invisible';
          callback?: (token: string) => void;
          'expired-callback'?: () => void;
          'error-callback'?: () => void;
        },
      ): number;
      reset(widgetId?: number): void;
      ready(callback: () => void): void;
      execute(siteKey: string, options: { action: string }): Promise<string>;
    };
  }
}

export interface CaptchaWidgetHandle {
  /**
   * Visible widgets (Turnstile / reCAPTCHA v2): the token from the last
   * solved challenge, or `null` when the user has not solved it yet (or it
   * expired). reCAPTCHA v3: executes a fresh challenge and returns its
   * token. Returns `null` when the widget is misconfigured or its script
   * failed to load.
   */
  getToken: () => Promise<string | null>;
  /** Clear the stored token and reset the visible widget for a fresh solve. */
  reset: () => void;
}

interface CaptchaWidgetProps {
  config: ResolvedCaptchaConfig;
  /** reCAPTCHA v3 action name (backend ignores it; defaults to `register`). */
  v3Action?: string;
}

/** One shared load promise per script URL, so two pages never load it twice. */
const scriptLoads = new Map<string, Promise<void>>();

function loadScript(src: string): Promise<void> {
  const cached = scriptLoads.get(src);
  if (cached) return cached;
  const promise = new Promise<void>((resolve, reject) => {
    const timer = window.setTimeout(() => {
      scriptLoads.delete(src);
      done(); reject(new Error(`Captcha script load timed out: ${src}`));
    }, 15_000);
    const done = () => window.clearTimeout(timer);
    const existing = document.querySelector<HTMLScriptElement>(
      `script[src="${src}"]`,
    );
    if (existing) {
      // R3 C-L7: an existing tag may still be loading (another
      // copy inserted it) — wait for its load/error instead of
      // resolving into a missing provider global. If it already
      // finished, the load event will not refire; the dataset
      // flag set by our own loader covers that case, and a
      // foreign finished tag is detected via readyState-ish
      // completion: fall through to resolve only when flagged.
      const alreadyLoaded =
        existing.dataset.xboardLoaded === '1' ||
        performance
          .getEntriesByName(src)
          .some((e) => (e as PerformanceResourceTiming).responseEnd > 0);
      if (alreadyLoaded) {
        done(); resolve();
        return;
      }
      existing.addEventListener('load', () => resolve(), { once: true });
      existing.addEventListener(
        'error',
        () => {
          scriptLoads.delete(src);
          existing.remove();
          done(); reject(new Error(`Failed to load captcha script: ${src}`));
        },
        { once: true },
      );
      return;
    }
    const script = document.createElement('script');
    script.src = src;
    script.async = true;
    script.defer = true;
    script.onload = () => { script.dataset.xboardLoaded = '1'; done(); resolve(); };
    script.onerror = () => {
      scriptLoads.delete(src);
      // Remove the dead tag: otherwise a retry finds the failed tag,
      // resolves immediately, and `turnstile.render` crashes because the
      // global was never defined. With the tag gone the retry inserts a
      // fresh one and genuinely reloads the script.
      script.remove();
      console.error(`[captcha] script load failed: ${src}`);
      done(); reject(new Error(`Failed to load captcha script: ${src}`));
    };
    document.head.appendChild(script);
  });
  scriptLoads.set(src, promise);
  return promise;
}

type WidgetStatus = 'loading' | 'ready' | 'error';

export const CaptchaWidget = forwardRef<CaptchaWidgetHandle, CaptchaWidgetProps>(
  function CaptchaWidget({ config, v3Action = 'register' }, ref) {
    const { t } = useI18n();
    const containerRef = useRef<HTMLDivElement>(null);
    const tokenRef = useRef<string | null>(null);
    const widgetIdRef = useRef<string | number | null>(null);
    const [status, setStatus] = useState<WidgetStatus>('loading');
    /**
     * Which step failed, so the page can tell a script-load failure
     * (network / content blocker) apart from a render failure (the
     * provider rejected the site key or the page's hostname). `null`
     * while loading / ready. `noglobal` means the script reported a
     * successful load but the provider global (`window.turnstile` /
     * `window.grecaptcha`) is still missing — a different failure from
     * both a network error and a render rejection, and previously
     * mislabelled as a script-load failure because `render()` threw
     * inside the same promise chain as `loadScript()`.
     */
    const [failStage, setFailStage] = useState<
      'script' | 'render' | 'noglobal' | null
    >(null);
    const [retryNonce, setRetryNonce] = useState(0);
    const v3PendingRef = useRef<Promise<string | null> | null>(null);
    const actionRef = useRef(v3Action);
    actionRef.current = v3Action;

    const type: CaptchaType | null = config.enabled ? config.type : null;
    const siteKey = config.enabled ? config.siteKey : null;
    const misconfigured = config.enabled && (!type || !siteKey);

    useImperativeHandle(ref, () => ({
      getToken: async () => {
        if (!config.enabled || !type || !siteKey) return null;
        if (type === 'recaptcha-v3') {
          if (typeof window.grecaptcha?.execute !== 'function') return null;
          if (v3PendingRef.current) return v3PendingRef.current;
          const pending = (async (): Promise<string | null> => {
            try {
              const token = await Promise.race([
                new Promise<string>((resolve, reject) => {
                  window.grecaptcha!.ready(() => {
                    window
                      .grecaptcha!.execute(siteKey, { action: actionRef.current })
                      .then(resolve, reject);
                  });
                }),
                new Promise<never>((_, reject) =>
                  window.setTimeout(() => reject(new Error('captcha timeout')), 15_000),
                ),
              ]);
              tokenRef.current = token;
              return token;
            } catch {
              return null;
            } finally {
              v3PendingRef.current = null;
            }
          })();
          v3PendingRef.current = pending;
          return pending;
        }
        // Visible widget: return the token from the last solved challenge.
        return tokenRef.current;
      },
      reset: () => {
        tokenRef.current = null;
        if (type === 'turnstile' && typeof widgetIdRef.current === 'string') {
          try {
            window.turnstile?.reset(widgetIdRef.current);
          } catch {
            // Widget already removed (e.g. unmounted); nothing to reset.
          }
        } else if (
          type === 'recaptcha' &&
          typeof widgetIdRef.current === 'number'
        ) {
          try {
            window.grecaptcha?.reset(widgetIdRef.current);
          } catch {
            // Widget already removed; nothing to reset.
          }
        }
      },
    }));

    useEffect(() => {
      if (!config.enabled || !type || !siteKey) return;
      let cancelled = false;
      tokenRef.current = null;
      widgetIdRef.current = null;

      if (type === 'recaptcha-v3') {
        // Invisible: no widget to render, just load the script; the token
        // is fetched on demand by getToken().
        setStatus('loading');
        setFailStage(null);
        void loadScript(recaptchaV3ScriptUrl(siteKey))
          .then(() => {
            if (!cancelled) setStatus('ready');
          })
          .catch(() => {
            if (!cancelled) {
              console.error('[captcha] script load failed (recaptcha-v3)');
              setFailStage('script');
              setStatus('error');
            }
          });
        return () => {
          cancelled = true;
        };
      }

      const scriptUrl =
        type === 'turnstile' ? TURNSTILE_SCRIPT_URL : RECAPTCHA_V2_SCRIPT_URL;
      setStatus('loading');
      setFailStage(null);
      void loadScript(scriptUrl)
        .then(() => {
          if (cancelled || !containerRef.current) return;
          const onSolved = (token: string) => {
            tokenRef.current = token;
          };
          const onExpired = () => {
            // Token expired before use: clear it and reset the widget so
            // the user can solve a fresh challenge instead of being stuck.
            tokenRef.current = null;
            if (type === 'turnstile' && typeof widgetIdRef.current === 'string') {
              try {
                window.turnstile?.reset(widgetIdRef.current);
              } catch {
                // ignore
              }
            } else if (
              type === 'recaptcha' &&
              typeof widgetIdRef.current === 'number'
            ) {
              try {
                window.grecaptcha?.reset(widgetIdRef.current);
              } catch {
                // ignore
              }
            }
          };
          const onError = () => {
            // The script loaded but the provider rejected the render
            // (bad site key / hostname not allowlisted): a different
            // failure from the script never loading at all.
            console.error('[captcha] render error (provider error-callback)');
            setFailStage('render');
            setStatus('error');
          };
          // Retry after a render error: clear any half-rendered widget
          // (reCAPTCHA v2 refuses to render twice into one container).
          containerRef.current.replaceChildren();
          if (type === 'turnstile') {
            // The script reported a successful load, but the provider
            // global may still be missing (e.g. the loaded script was
            // not the provider's, or it failed to execute). Previously
            // this crashed on `window.turnstile!.render` and the throw
            // was caught by the `.catch()` below, mislabelling a render
            // problem as a script-load failure.
            if (typeof window.turnstile !== 'object') {
              console.error(
                '[captcha] provider global missing after script load',
                typeof window.turnstile,
              );
              if (!cancelled) {
                setFailStage('noglobal');
                setStatus('error');
              }
              return;
            }
            try {
              widgetIdRef.current = window.turnstile.render(
                containerRef.current,
                {
                  sitekey: siteKey,
                  theme: 'auto',
                  callback: onSolved,
                  'expired-callback': onExpired,
                  'error-callback': onError,
                },
              );
            } catch (error) {
              console.error('[captcha] render threw', error);
              if (!cancelled) {
                setFailStage('render');
                setStatus('error');
              }
              return;
            }
          } else {
            if (typeof window.grecaptcha !== 'object') {
              console.error(
                '[captcha] provider global missing after script load',
                typeof window.grecaptcha,
              );
              if (!cancelled) {
                setFailStage('noglobal');
                setStatus('error');
              }
              return;
            }
            try {
              widgetIdRef.current = window.grecaptcha.render(
                containerRef.current,
                {
                  sitekey: siteKey,
                  theme: document.documentElement.classList.contains('dark') ? 'dark' : 'light',
                  callback: onSolved,
                  'expired-callback': onExpired,
                  'error-callback': onError,
                },
              );
            } catch (error) {
              console.error('[captcha] render threw', error);
              if (!cancelled) {
                setFailStage('render');
                setStatus('error');
              }
              return;
            }
          }
          if (!cancelled) setStatus('ready');
        })
        .catch(() => {
          // Only reachable when loadScript() itself rejects: a genuine
          // script-load failure. Render throws are handled above and
          // never reach this catch any more.
          if (!cancelled) {
            console.error('[captcha] script load failed');
            setFailStage('script');
            setStatus('error');
          }
        });

      return () => {
        cancelled = true;
        // Remove the rendered widget so a config change / remount never
        // leaves a stale challenge behind.
        if (type === 'turnstile' && typeof widgetIdRef.current === 'string') {
          try {
            window.turnstile?.remove(widgetIdRef.current);
          } catch {
            // ignore
          }
        }
        widgetIdRef.current = null;
        tokenRef.current = null;
      };
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [config.enabled, type, siteKey, retryNonce]);

    if (!config.enabled) return null;

    if (misconfigured) {
      return (
        <p className="text-sm text-warning">
          {t('auth.captchaNotConfigured')}
        </p>
      );
    }

    if (type === 'recaptcha-v3') {
      // Invisible challenge: nothing to show (Google injects its own badge).
      // Still surface a load failure, otherwise the user would hit a bare
      // "complete the verification" error with no way to recover.
      if (status === 'error') {
        return (
          <div className="space-y-1.5">
            <p className="text-sm text-danger">{t('auth.captchaLoadFailed')}</p>
            <button
              type="button"
              className="text-sm font-medium text-brand hover:underline"
              onClick={() => setRetryNonce((n) => n + 1)}
            >
              {t('auth.captchaRetry')}
            </button>
          </div>
        );
      }
      return null;
    }

    return (
      <div className="space-y-1.5">
        {status === 'loading' && (
          <p className="text-sm text-muted">{t('auth.captchaLoading')}</p>
        )}
        {status === 'error' && (
          <>
            <p className="text-sm text-danger">
              {failStage === 'render'
                ? t('auth.captchaRenderFailed')
                : failStage === 'noglobal'
                  ? t('auth.captchaGlobalMissing')
                  : t('auth.captchaLoadFailed')}
            </p>
            <button
              type="button"
              className="text-sm font-medium text-brand hover:underline"
              onClick={() => setRetryNonce((n) => n + 1)}
            >
              {t('auth.captchaRetry')}
            </button>
          </>
        )}
        <div ref={containerRef} />
      </div>
    );
  },
);
