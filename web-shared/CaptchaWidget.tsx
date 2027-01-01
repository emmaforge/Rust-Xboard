import {
  forwardRef,
  useCallback,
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
} from './captcha';
import { startChallenge } from './challenge';
import { forgetScript, loadScript } from './script-loader';

// The two apps supply their own translations, default action and v2 theme.
// The provider lifecycle and single-use challenge handling stay identical.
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

export interface CaptchaWidgetProps {
  config: ResolvedCaptchaConfig;
  v3Action?: string;
}

interface Props extends CaptchaWidgetProps {
  v3Action: string;
  theme: 'light' | 'dark';
  labels: Record<'missing' | 'loading' | 'script' | 'render' | 'noglobal' | 'retry', string>;
}

type WidgetStatus = 'loading' | 'ready' | 'script' | 'render' | 'noglobal';

export const CaptchaWidget = forwardRef<CaptchaWidgetHandle, Props>(
  function CaptchaWidget({ config, v3Action, theme, labels }, ref) {
    const containerRef = useRef<HTMLDivElement>(null);
    const tokenRef = useRef<string | null>(null);
    const widgetIdRef = useRef<string | number | null>(null);
    const [status, setStatus] = useState<WidgetStatus>('loading');
    const [retryNonce, setRetryNonce] = useState(0);
    const v3PendingRef = useRef<ReturnType<typeof startChallenge> | null>(null);
    const type: CaptchaType | null = config.enabled ? config.type : null;
    const siteKey = config.enabled ? config.siteKey : null;
    const misconfigured = config.enabled && (!type || !siteKey);

    const reset = useCallback(() => {
      tokenRef.current = null;
      v3PendingRef.current?.cancel();
      v3PendingRef.current = null;
      const id = widgetIdRef.current;
      try {
        if (typeof id === 'string') window.turnstile?.reset(id);
        if (typeof id === 'number') window.grecaptcha?.reset(id);
      } catch {
        // The provider may already have detached this widget.
      }
    }, []);

    useImperativeHandle(ref, () => ({
      reset,
      getToken: async () => {
        if (!type || !siteKey || status !== 'ready') return null;
        if (type !== 'recaptcha-v3') return tokenRef.current;
        const provider = window.grecaptcha;
        if (!provider) return null;
        if (v3PendingRef.current) return v3PendingRef.current.result;
        const request = startChallenge(provider, siteKey, v3Action);
        request.result = request.result.then((token) => {
          if (v3PendingRef.current !== request) return null;
          v3PendingRef.current = null;
          return token;
        });
        v3PendingRef.current = request;
        return request.result;
      },
    }));

    useEffect(() => {
      if (!type || !siteKey) return;
      let cancelled = false;
      const src = type === 'turnstile' ? TURNSTILE_SCRIPT_URL
        : type === 'recaptcha' ? RECAPTCHA_V2_SCRIPT_URL : recaptchaV3ScriptUrl(siteKey);
      const ready = () => type === 'turnstile'
        ? typeof window.turnstile?.render === 'function'
        : type === 'recaptcha'
          ? typeof window.grecaptcha?.render === 'function'
          : typeof window.grecaptcha?.execute === 'function' && typeof window.grecaptcha.ready === 'function';

      setStatus('loading');
      void loadScript(src, ready).then(() => {
        if (cancelled) return;
        if (!ready()) {
          forgetScript(src);
          setStatus('noglobal');
          return;
        }
        if (type === 'recaptcha-v3') {
          setStatus('ready');
          return;
        }
        const container = containerRef.current;
        if (!container) return;
        let failed = false;
        const onError = () => {
          if (cancelled) return;
          failed = true;
          tokenRef.current = null;
          setStatus('render');
        };
        const options = {
          sitekey: siteKey,
          callback: (token: string) => {
            if (!cancelled && !failed) tokenRef.current = token;
          },
          'expired-callback': () => { if (!cancelled) reset(); },
          'error-callback': onError,
        };
        try {
          container.replaceChildren();
          widgetIdRef.current = type === 'turnstile'
            ? window.turnstile!.render(container, { ...options, theme: 'auto' })
            : window.grecaptcha!.render(container, { ...options, theme });
          if (!failed) setStatus('ready');
        } catch {
          onError();
        }
      }, () => {
        if (!cancelled) setStatus('script');
      });

      return () => {
        cancelled = true;
        const id = widgetIdRef.current;
        widgetIdRef.current = null;
        tokenRef.current = null;
        v3PendingRef.current?.cancel();
        v3PendingRef.current = null;
        try {
          if (typeof id === 'string') window.turnstile?.remove(id);
          if (typeof id === 'number') window.grecaptcha?.reset(id);
        } catch {
          // Provider was already detached.
        }
      };
    }, [type, siteKey, retryNonce, theme, v3Action, reset]);

    if (!config.enabled) return null;
    if (misconfigured) return <p className="text-sm text-warning">{labels.missing}</p>;
    const error = status !== 'ready' && status !== 'loading';
    if (type === 'recaptcha-v3' && !error) return null;
    return (
      <div className="space-y-1.5">
        {status === 'loading' && <p className="text-sm text-muted">{labels.loading}</p>}
        {error && (
          <>
            <p className="text-sm text-danger">{labels[status]}</p>
            <button type="button" className="text-sm font-medium text-brand hover:underline"
              onClick={() => setRetryNonce((n) => n + 1)}>
              {labels.retry}
            </button>
          </>
        )}
        {type !== 'recaptcha-v3' && <div key={retryNonce} ref={containerRef} />}
      </div>
    );
  },
);
