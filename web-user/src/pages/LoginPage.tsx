import { useMutation, useQuery } from '@tanstack/react-query';
import { Link, useNavigate } from '@tanstack/react-router';
import { type FormEvent, useEffect, useMemo, useRef, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope } from '@/api/client';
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

  const guestConfig = useQuery({
    queryKey: ['guest', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 300_000,
  });

  // Automatically exchange `?verify=` magic link token if present in URL
  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    // Legacy mail links carried the token in the hash fragment
    // (`#/login?verify=…`); accept both shapes.
    const hashParams = new URLSearchParams(
      window.location.hash.split('?')[1] ?? '',
    );
    const verifyToken = params.get('verify') ?? hashParams.get('verify');
    if (!verifyToken) return;

    let cancelled = false;
    void (async () => {
      try {
        const authData = unwrapEnvelope(
          await apiClient.GET('/api/v1/passport/auth/token2Login', {
            params: { query: { verify: verifyToken } },
          }),
        );
        if (!cancelled) {
          setAuthFromResponse(authData);
          void navigate({ to: '/dashboard' });
        }
      } catch (err) {
        if (!cancelled && err instanceof ApiRequestError) {
          toast.error(t(err.message));
        }
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [navigate, setAuthFromResponse, t, toast]);

  // Captcha config from the guest endpoint. Both tabs carry the
  // challenge (anti-abuse for login); the backend verifies the token
  // before any credential check — `login()` and, since R-L7,
  // `loginWithMailLink` too.
  const captcha = useMemo(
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
      if (authData.requires_two_factor && authData.two_factor_token) {
        // Admin account with 2FA: finish the challenge here instead of
        // bouncing the owner to the admin console — the same account
        // holds their subscription.
        setTwoFactorToken(authData.two_factor_token);
        return;
      }
      setAuthFromResponse(authData);
      void navigate({ to: '/dashboard' });
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'));
    },
    // Tokens are single-use; reset the widget for a fresh challenge.
    onSettled: () => captchaRef.current?.reset(),
  });

  const [twoFactorToken, setTwoFactorToken] = useState<string | null>(null);
  const [twoFactorCode, setTwoFactorCode] = useState('');
  const twoFactorMutation = useMutation({
    mutationFn: async (code: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/loginTwoFactor', {
          body: { two_factor_token: twoFactorToken ?? '', code },
        }),
      ),
    onSuccess: (authData) => {
      setAuthFromResponse(authData);
      void navigate({ to: '/dashboard' });
    },
    onError: (err) => {
      if (err instanceof ApiRequestError && (err.status === 400 || err.status === 429)) {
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
            ...captchaRequestFields(captcha.type, token),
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
    // P3-M3: the guest config failed to load, so `captcha.enabled`
    // is unknown — submitting now would send no token and fail with
    // a bare captcha error. Block until the config loads (retry
    // above) instead.
    if (guestConfig.isError) return;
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
    // P3-M3: same config-error block as the password submit above.
    if (guestConfig.isError) return;
    if (!magicEmail.trim()) return;
    if (!captcha.enabled) {
      magicLinkMutation.mutate(null);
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
            twoFactorMutation.mutate(twoFactorCode.trim());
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
                <button type="button" className="login-reveal" aria-label={t('login.showPassword')} aria-pressed={showPassword} onClick={() => setShowPassword(!showPassword)}>
                  {showPassword ? <EyeOff /> : <Eye />}
                </button>
              </div>
            </div>

            {captcha.enabled && <CaptchaWidget ref={captchaRef} config={captcha} />}

            <Button
              type="submit"
              className="w-full"
              disabled={loginMutation.isPending || guestConfig.isError}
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

            {captcha.enabled && <CaptchaWidget ref={captchaRef} config={captcha} />}

            <Button
              type="submit"
              className="w-full"
              disabled={magicLinkMutation.isPending || guestConfig.isError}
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
