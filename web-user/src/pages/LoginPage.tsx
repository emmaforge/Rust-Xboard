import { useMutation, useQuery } from '@tanstack/react-query';
import { Link, useNavigate } from '@tanstack/react-router';
import { type FormEvent, useEffect, useMemo, useRef, useState } from 'react';
import { ApiRequestError, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { CaptchaWidget, type CaptchaWidgetHandle } from '@/components/CaptchaWidget';
import { LoginShell } from '@/components/layout/LoginShell';
import { captchaRequestFields, resolveCaptchaConfig } from '@/lib/captcha';
import { ArrowRight, Eye, EyeOff, LockKeyhole, Mail } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/controls';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useAuth } from '@/providers/auth';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

// Round-5 U5: magic-link exchange lives outside the component.
// StrictMode double-mount / leaving the page mid-flight used to
// discard the response after the one-time token was consumed.
let magicExchangePromise: Promise<unknown> | null = null;
let magicExchangeToken: string | null = null;
// Round-6 V5 (C-M7): 2FA challenge survives leaving/remounting.
let magicTwoFactorToken: string | null = null;
if (typeof window !== 'undefined') {
  window.addEventListener('xboard:logout', () => {
    magicTwoFactorToken = null;
    magicExchangePromise = null;
    magicExchangeToken = null;
  });
}

export function LoginPage() {
  const { t } = useI18n();
  const { setAuthFromResponse } = useAuth();
  const navigate = useNavigate();
  const toast = useToast();

  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const [showPassword, setShowPassword] = useState(false);
  const [magicEmail, setMagicEmail] = useState('');
  const captchaRef = useRef<CaptchaWidgetHandle>(null);
  const submittingRef = useRef(false);
  const [twoFactorToken, setTwoFactorTokenState] = useState<string | null>(magicTwoFactorToken);
  const setTwoFactorToken = (v: string | null) => {
    magicTwoFactorToken = v;
    setTwoFactorTokenState(v);
  };
  const [twoFactorCode, setTwoFactorCode] = useState('');

  const guestConfig = useQuery({
    queryKey: ['guest', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 30_000,
  });

  const magicExchangeStartedRef = useRef(false);
  const tRef = useRef(t);
  tRef.current = t;
  const toastRef = useRef(toast);
  toastRef.current = toast;

  // Automatically exchange `?verify=` magic link token if present in URL.
  // One-shot: i18n dictionary loads change `t` identity and must not
  // re-exchange the single-use token; strip it from the URL first so
  // back/refresh cannot replay it either.
  useEffect(() => {
    if (magicExchangeStartedRef.current) return;
    const params = new URLSearchParams(window.location.search);
    // Legacy mail links carried the token in the hash fragment
    // (`#/login?verify=…`); accept both shapes.
    const hashParams = new URLSearchParams(
      window.location.hash.split('?')[1] ?? '',
    );
    const verifyToken = params.get('verify') ?? hashParams.get('verify');
    if (!verifyToken) return;
    magicExchangeStartedRef.current = true;
    params.delete('verify');
    const cleanSearch = params.toString();
    window.history.replaceState(
      null,
      '',
      `${window.location.pathname}${cleanSearch ? `?${cleanSearch}` : ''}`,
    );

    if (!magicExchangePromise || magicExchangeToken !== verifyToken) {
      magicExchangeToken = verifyToken;
      magicExchangePromise = apiClient
        .GET('/api/v1/passport/auth/token2Login', {
          params: { query: { verify: verifyToken } },
        })
        .then((res) => unwrapEnvelope(res));
    }
    void (async () => {
      try {
        const authData = (await magicExchangePromise) as Schemas['AuthDataResponse'] & {
          requires_two_factor?: boolean;
          two_factor_token?: string | null;
        };
        if (authData.requires_two_factor) {
          if (authData.two_factor_token) setTwoFactorToken(authData.two_factor_token);
          else toastRef.current.error(tRef.current('Request failed, please try again later'));
          return;
        }
        setTwoFactorToken(null);
        setAuthFromResponse(authData);
        void navigate({ to: '/dashboard', replace: true });
      } catch (err) {
        // Network errors toast too (not just ApiRequestError).
        toastRef.current.error(
          err instanceof ApiRequestError
            ? tRef.current(err.message)
            : tRef.current('Request failed, please try again later'),
        );
      } finally {
        // Settle cleanup: a failed exchange can retry with a fresh
        // link; a succeeded one cannot replay from the cache.
        if (magicExchangeToken === verifyToken) {
          magicExchangePromise = null;
          magicExchangeToken = null;
        }
      }
    })();
  }, [navigate, setAuthFromResponse]);

  // Captcha config from the guest endpoint. Both tabs carry the
  // challenge (anti-abuse for login); the backend verifies the token
  // before any credential check — `login()` and, since R-L7,
  // `loginWithMailLink` too.
  // Password login is gated by the admin captcha switch (admins log in
  // here too); the magic-link tab uses the user switch.
  const captcha = useMemo(
    () => resolveCaptchaConfig(guestConfig.data, 'admin'),
    [guestConfig.data],
  );
  const magicCaptcha = useMemo(
    () => resolveCaptchaConfig(guestConfig.data),
    [guestConfig.data],
  );

  const loginMutation = useMutation({
    mutationFn: async (token: string | null) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/login', {
          body: {
            email: email.trim(),
            password,
            ...captchaRequestFields(captcha.type, token),
          },
        }),
      ),
    onSuccess: (authData) => {
      if (authData.requires_two_factor && !authData.two_factor_token) {
        toast.error(t('Request failed, please try again later'));
        return;
      }
      if (authData.requires_two_factor && authData.two_factor_token) {
        // Admin account with 2FA: finish the challenge here instead of
        // bouncing the owner to the admin console — the same account
        // holds their subscription.
        setTwoFactorToken(authData.two_factor_token);
        return;
      }
      setTwoFactorToken(null);
      setAuthFromResponse(authData);
      void navigate({ to: '/dashboard' });
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'));
    },
    // Tokens are single-use; reset the widget for a fresh challenge.
    onSettled: () => captchaRef.current?.reset(),
  });

  const twoFactorMutation = useMutation({
    mutationFn: async (code: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/loginTwoFactor', {
          body: { two_factor_token: twoFactorToken ?? '', code },
        }),
      ),
    onSuccess: (authData) => {
      setTwoFactorToken(null);
      setTwoFactorCode('');
      setAuthFromResponse(authData);
      void navigate({ to: '/dashboard' });
    },
    onError: (err) => {
      if (err instanceof ApiRequestError && err.code === 400003) {
        // Wrong code: challenge stays alive, only clear the input.
        setTwoFactorCode('');
      } else if (
        err instanceof ApiRequestError &&
        (err.code === 400004 || err.status === 429)
      ) {
        setTwoFactorToken(null);
        setTwoFactorCode('');
      }
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'));
    },
  });

  const magicLinkMutation = useMutation({
    mutationFn: async (token: string | null) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/loginWithMailLink', {
          body: {
            email: magicEmail.trim(),
            redirect: '/dashboard',
            ...captchaRequestFields(magicCaptcha.type, token),
          },
        }),
      ),
    onSuccess: () => {
      toast.success(t('auth.magicLinkSent'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'));
    },
    // Tokens are single-use; reset the widget for a fresh challenge.
    onSettled: () => captchaRef.current?.reset(),
  });

  const handlePasswordSubmit = async (e: FormEvent) => {
    e.preventDefault();
    // Round-8 C8-P2-11: guard the captcha getToken window.
    if (submittingRef.current || loginMutation.isPending) return;
    submittingRef.current = true;
    try {
      await handlePasswordSubmitInner();
    } finally {
      submittingRef.current = false;
    }
  };

  const handlePasswordSubmitInner = async () => {
    // P3-M3: the guest config failed to load, so `captcha.enabled`
    // is unknown — submitting now would send no token and fail with
    // a bare captcha error. Block until the config loads (retry
    // above) instead.
    if ((guestConfig.isError || guestConfig.isLoading)) return;
    if (!email.trim() || !password) return;
    if (!captcha.enabled) {
      loginMutation.mutate(null);
      return;
    }
    if (!captcha.type || !captcha.siteKey) {
      toast.error(t('auth.captchaNotConfigured'));
      return;
    }
    const token = await captchaRef.current?.getToken();
    if (!token) {
      toast.error(t('auth.captchaRequired'));
      return;
    }
    loginMutation.mutate(token);
  };

  const handleMagicSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (submittingRef.current || magicLinkMutation.isPending) return;
    submittingRef.current = true;
    try {
      await handleMagicSubmitInner();
    } finally {
      submittingRef.current = false;
    }
  };

  const handleMagicSubmitInner = async () => {
    // P3-M3: same config-error block as the password submit above.
    if ((guestConfig.isError || guestConfig.isLoading)) return;
    if (!magicEmail.trim()) return;
    if (!magicCaptcha.enabled) {
      magicLinkMutation.mutate(null);
      return;
    }
    if (!magicCaptcha.type || !magicCaptcha.siteKey) {
      toast.error(t('auth.captchaNotConfigured'));
      return;
    }
    const token = await captchaRef.current?.getToken();
    if (!token) {
      toast.error(t('auth.captchaRequired'));
      return;
    }
    magicLinkMutation.mutate(token);
  };

  return (
    <LoginShell
      description={guestConfig.data?.app_description}
      logo={guestConfig.data?.logo}
      appName={guestConfig.data?.app_name}
      background={guestConfig.data?.frontend_background_url}
      backgroundMobile={guestConfig.data?.frontend_background_url_mobile}
      loading={guestConfig.isLoading}
      configReady={guestConfig.isSuccess}
    >
      <div className="mb-7">
        <h1 className="text-2xl sm:text-[1.75rem] font-bold tracking-tight text-foreground">
          {t('auth.signInTitle')}
        </h1>
        <p className="mt-1.5 text-sm text-secondary leading-relaxed">{t('auth.signInSubtitle')}</p>
      </div>

      {/* P3-M3: the guest config failed to load, so the page cannot
          tell whether human verification is required — submitting
          would send no token and fail with a bare captcha error.
          Show the failure with a retry and block both submits until
          the config loads. */}
      {guestConfig.isError && (
        <div className="mb-6 space-y-1.5">
          <p className="text-sm text-danger">{t('auth.configLoadFailed')}</p>
          <button
            type="button"
            className="text-sm font-medium text-brand hover:underline"
            onClick={() => void guestConfig.refetch()}
          >
            {t('auth.captchaRetry')}
          </button>
        </div>
      )}

      {twoFactorToken ? (
        <form
          className="space-y-4"
          onSubmit={(e) => {
            e.preventDefault();
            if (!twoFactorMutation.isPending) twoFactorMutation.mutate(twoFactorCode.trim());
          }}
        >
          <div className="space-y-1.5">
            <Label htmlFor="login-two-factor">{t('auth.twoFactorCode')}</Label>
            <div className="login-field">
              <LockKeyhole aria-hidden="true" />
              <Input
                id="login-two-factor"
                inputMode="numeric"
                autoComplete="one-time-code"
                required
                value={twoFactorCode}
                onChange={(e) => setTwoFactorCode(e.target.value)}
                placeholder={t('auth.twoFactorPlaceholder')}
              />
            </div>
            <p className="text-xs text-secondary">{t('auth.twoFactorHint')}</p>
          </div>
          <Button
            type="submit"
            className="w-full"
            disabled={twoFactorMutation.isPending || twoFactorCode.trim().length < 6}
          >
            {t('auth.twoFactorBtn')} <ArrowRight size={20} aria-hidden="true" />
          </Button>
        </form>
      ) : (
      <Tabs defaultValue="password" className="w-full">
        {guestConfig.data?.is_login_with_mail_link ? (
          <TabsList className="grid w-full grid-cols-2 mb-6">
            <TabsTrigger value="password">{t('auth.passwordTab')}</TabsTrigger>
            <TabsTrigger value="magic">{t('auth.magicLinkTab')}</TabsTrigger>
          </TabsList>
        ) : null}

        <TabsContent value="password">
          <form onSubmit={handlePasswordSubmit} className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor="login-email">{t('auth.email')}</Label>
              <div className="login-field">
                <Mail aria-hidden="true" />
                <Input
                id="login-email"
                type="email"
                autoComplete="email"
                required
                value={email}
                onChange={(e) => setEmail(e.target.value)}
                placeholder={t('auth.emailPlaceholder')}
              />

              </div>
            </div>

            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <Label htmlFor="login-password">{t('auth.password')}</Label>
                <Link
                  to="/forgot-password"
                  className="text-xs font-medium text-brand hover:underline"
                >
                  {t('auth.forgotLink')}
                </Link>
              </div>
              <div className="login-field">
                <LockKeyhole aria-hidden="true" />
                <Input
                id="login-password"
                type={showPassword ? "text" : "password"}
                autoComplete="current-password"
                required
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder={t('auth.passwordPlaceholder')}
              />
                <button type="button" className="login-reveal" aria-label={showPassword ? t('login.hidePassword') : t('login.showPassword')} aria-pressed={showPassword} onClick={() => setShowPassword(!showPassword)}>
                  {showPassword ? <EyeOff /> : <Eye />}
                </button>
              </div>
            </div>

            {captcha.enabled && <CaptchaWidget ref={captchaRef} config={captcha} />}

            <Button
              type="submit"
              className="w-full"
              disabled={loginMutation.isPending || (guestConfig.isError || guestConfig.isLoading)}
            >
              {t('auth.signInBtn')} <ArrowRight size={20} aria-hidden="true" />
            </Button>
          </form>
        </TabsContent>

        <TabsContent value="magic">
          <form onSubmit={handleMagicSubmit} className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor="magic-email">{t('auth.email')}</Label>
              <div className="login-field">
                <Mail aria-hidden="true" />
                <Input
                id="magic-email"
                type="email"
                autoComplete="email"
                required
                value={magicEmail}
                onChange={(e) => setMagicEmail(e.target.value)}
                placeholder={t('auth.emailPlaceholder')}
              />

              </div>
            </div>

            {magicCaptcha.enabled && <CaptchaWidget ref={captchaRef} config={magicCaptcha} />}

            <Button
              type="submit"
              className="w-full"
              disabled={magicLinkMutation.isPending || (guestConfig.isError || guestConfig.isLoading)}
            >
              {t('auth.sendMagicLinkBtn')}
            </Button>
          </form>
        </TabsContent>
      </Tabs>
      )}

      <div className="mt-6 border-t border-border pt-5 text-center text-sm text-secondary">
        <span>{t('auth.noAccount')} </span>
        <Link to="/register" className="font-medium text-brand hover:underline">
          {t('auth.goRegister')}
        </Link>
      </div>
    </LoginShell>
  );
}
