import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQuery } from '@tanstack/react-query';
import { useNavigate } from '@tanstack/react-router';
import { ArrowRight, Eye, EyeOff, LockKeyhole, Mail } from 'lucide-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useForm } from 'react-hook-form';
import { z } from 'zod';
import {
  ApiRequestError,
  apiClient,
  getSecurePath,
  setSecurePath,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { CaptchaWidget, type CaptchaWidgetHandle } from '@/components/CaptchaWidget';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { LanguageSwitcher } from '@/components/LanguageSwitcher';
import { ThemeToggle } from '@/components/ThemeToggle';
import { captchaRequestFields, resolveAdminCaptchaConfig } from '@/lib/captcha';
import { isSafeImageUrl } from '@/lib/safeUrl';
import { useWriteLock } from '@/lib/use-write-lock';
import { useAdminAuth } from '@/providers/auth';
import { useToast } from '@/providers/toast';
import { t, useLocale } from '@/i18n';
import './LoginPage.css';

const createLoginSchema = () => z.object({
  email: z.string().trim().email(t('login.k001')),
  password: z.string().min(6, t('login.k002')),
  securePath: z.string().trim().min(1, t('login.k003')),
});

type LoginFormValues = z.infer<ReturnType<typeof createLoginSchema>>;

export function LoginPage() {
  const { setAdminAuth } = useAdminAuth();
  const navigate = useNavigate();
  const toast = useToast();

  const isInjectedSecurePath =
    typeof window !== 'undefined' && Boolean(window.__XBOARD_SECURE_PATH__);

  // Brand follows the site name from admin "站点基础" app_name:
  // "{site name} 管理控制台". Only the site-name part follows the
  // setting; the suffix stays. While loading, render blank so no
  // hardcoded name flashes; only once loaded and genuinely empty
  // does the name fall back to 'Xboard'.
  const siteNameQuery = useQuery({
    queryKey: ['admin', 'site-name'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 300_000,
  });
  const siteName = siteNameQuery.isLoading
    ? ''
    : siteNameQuery.data?.app_name?.trim()
      ? siteNameQuery.data.app_name.trim()
      : 'Xboard';
  // Site logo from the admin "站点基础" `logo` setting (same guest
  // config as the site name). Empty/absent = no logo — the login page
  // shows the name text only, with no placeholder icon.
  const logoRaw = siteNameQuery.data?.logo?.trim() ?? '';
  const logoUrl = isSafeImageUrl(logoRaw) ? logoRaw : null;

  // Subscribe to locale changes so the page re-renders when the
  // language is switched from the header (the static `t()` reads the
  // current locale at render time).
  const { locale } = useLocale();
  const loginSchema = useMemo(createLoginSchema, [locale]);
  const { runWrite } = useWriteLock();

  const [showPassword, setShowPassword] = useState(false);

  // Admin-login human verification (`admin_captcha_enable` setting):
  // same provider config (type + site keys) as the user login, gated
  // on its own switch. The widget renders only when enabled.
  const captchaRef = useRef<CaptchaWidgetHandle>(null);
  const pendingSecurePathRef = useRef<string | null>(null);
  const captchaConfig = resolveAdminCaptchaConfig(siteNameQuery.data ?? null);

  const form = useForm<LoginFormValues>({
    resolver: zodResolver(loginSchema),
    defaultValues: {
      email: '',
      password: '',
      securePath: getSecurePath(),
    },
  });
  useEffect(() => {
    if (form.formState.isSubmitted) void form.trigger();
  }, [locale, form]);

  const loginMutation = useMutation({
    mutationFn: async (values: LoginFormValues) => {
      // P3-M3: the site config failed to load, so the admin-captcha
      // switch is unknown — submitting now would send no token and
      // fail with a bare captcha error. Block until the config loads
      // (retry in the banner below).
      if (!siteNameQuery.isSuccess) {
        throw new ApiRequestError(t(siteNameQuery.isError ? 'login.k032' : 'common.loading'), 400);
      }
      // Round-8 C8-P2-10: persist the typed secure path only
      // after a successful admin login (a typo must not overwrite
      // the working stored path).
      // When the admin captcha is on, the challenge must be solved
      // first; the backend rejects a missing/invalid token with 400.
      let captchaFields = {};
      if (captchaConfig.enabled) {
        const token = await captchaRef.current?.getToken();
        if (!token) {
          throw new ApiRequestError(t('login.k029'), 400);
        }
        captchaFields = captchaRequestFields(captchaConfig.type, token);
      }
      const auth = unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/login', {
          body: {
            email: values.email,
            password: values.password,
            ...captchaFields,
          },
        }),
      );
      if (!auth.is_admin) {
        throw new ApiRequestError(t('login.k004'), 403);
      }
      return { auth, email: values.email, securePath: values.securePath };
    },
    onSuccess: ({ auth, email, securePath }) => {
      if (!isInjectedSecurePath) {
        pendingSecurePathRef.current = securePath;
      }
      if (auth.requires_two_factor && !auth.two_factor_token) {
        toast.error(t('login.k005'));
        return;
      }
      if (auth.requires_two_factor && auth.two_factor_token) {
        setTwoFactor({ token: auth.two_factor_token, email });
        return;
      }
      if (!auth.auth_data) {
        toast.error(t('login.k005'));
        return;
      }
      if (!isInjectedSecurePath && pendingSecurePathRef.current) {
        setSecurePath(pendingSecurePathRef.current);
      }
      setAdminAuth(auth, email);
      void navigate({ to: '/dashboard' });
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('login.k005'));
    },
    // Tokens are single-use: reset the widget so a retry (or the next
    // login) solves a fresh challenge instead of resending a dead token.
    onSettled: () => {
      captchaRef.current?.reset();
    },
  });

  // Second step: admin 2FA challenge issued by the password login above.
  const [twoFactor, setTwoFactor] = useState<{ token: string; email: string } | null>(null);
  const [twoFactorCode, setTwoFactorCode] = useState('');
  const twoFactorMutation = useMutation({
    mutationFn: async (code: string) => {
      const auth = unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/loginTwoFactor', {
          body: {
            two_factor_token: twoFactor?.token ?? '',
            code,
          },
        }),
      );
      // C7-P2-5: is_admin check inside mutationFn so failures go
      // through onError (toast), not an unhandled rejection.
      if (!auth.is_admin || !auth.auth_data) {
        throw new ApiRequestError(t('login.k004'), 403);
      }
      return auth;
    },
    onSuccess: (auth) => {
      if (!isInjectedSecurePath && pendingSecurePathRef.current) {
        setSecurePath(pendingSecurePathRef.current);
      }
      setAdminAuth(auth, twoFactor?.email ?? '');
      void navigate({ to: '/dashboard' });
    },
    onError: (err) => {
      if (
        err instanceof ApiRequestError &&
        (err.code === 400004 || err.status === 429)
      ) {
        // Challenge expired or too many guesses: back to the password step.
        setTwoFactor(null);
        setTwoFactorCode('');
      }
      toast.error(err instanceof ApiRequestError ? err.message : t('login.k005'));
    },
  });

  // Clean gradient stage + centered white card, same structure as the
  // user login pages (LoginShell): brand top-left, controls top-right,
  // card in the middle, footer at the bottom. No photo, no 50/50
  // split, no dark panel, no decoration. Form content, captcha and
  // auth logic are unchanged.
  return (
    <div className="admin-login-stage">
      <header className="admin-login-header">
        <div className="admin-login-brand">
          {logoUrl && (
            <img
              src={logoUrl}
              alt={siteName}
              onError={(e) => {
                e.currentTarget.style.display = 'none';
              }}
            />
          )}
          <span>{siteName ? t('login.k015', { name: siteName }) : ''}</span>
        </div>
        <div className="admin-login-controls">
          <LanguageSwitcher />
          <ThemeToggle />
        </div>
      </header>

      <main className="admin-login-layout">
        <section className="admin-login-card">
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('login.k007')}</h1>
          <p className="mt-1.5 text-sm text-secondary">
            {t('login.k014')}
          </p>

          {/* P3-M3: the site config failed to load, so the page cannot
              tell whether the admin captcha is required — submitting
              would send no token and fail with a bare captcha error.
              Show the failure with a retry and block the password
              submit until the config loads. (The 2FA step needs no
              config and is not blocked.) */}
          {siteNameQuery.isError && (
            <div className="mt-5 space-y-1.5">
              <p className="text-sm text-danger">{t('login.k032')}</p>
              <button
                type="button"
                className="text-sm font-medium text-brand hover:underline"
                onClick={() => void siteNameQuery.refetch()}
              >
                {t('login.k027')}
              </button>
            </div>
          )}

          {twoFactor ? (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                void runWrite(() => twoFactorMutation.mutateAsync(twoFactorCode));
              }}
              className="mt-7 space-y-4"
            >
              <div className="space-y-1.5">
                <Label htmlFor="admin-two-factor-code">{t('login.k018')}</Label>
                <Input
                  id="admin-two-factor-code"
                  autoComplete="one-time-code"
                  placeholder="123456"
                  maxLength={9}
                  disabled={twoFactorMutation.isPending}
                  value={twoFactorCode}
                  onChange={(e) =>
                    setTwoFactorCode(e.target.value.replace(/[^A-Za-z0-9-]/g, '').slice(0, 9))
                  }
                />
                <p className="text-xs text-secondary">{t('login.k019')}</p>
              </div>
              <Button
                type="submit"
                size="lg"
                className="w-full mt-2"
                disabled={twoFactorMutation.isPending || twoFactorCode.trim().length < 6}
              >
                {twoFactorMutation.isPending ? t('login.k012') : t('login.k020')}
              </Button>
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="w-full"
                disabled={twoFactorMutation.isPending}
                onClick={() => {
                  setTwoFactor(null);
                  setTwoFactorCode('');
                }}
              >
                {t('login.k021')}
              </Button>
            </form>
          ) : (
            <form
              onSubmit={form.handleSubmit((vals) => runWrite(() => loginMutation.mutateAsync(vals)))}
              className="mt-7 space-y-4"
            >
              <div className="space-y-1.5">
                <Label htmlFor="admin-email">{t('login.k008')}</Label>
                <div className="admin-login-field">
                  <Mail aria-hidden="true" />
                  <Input
                    id="admin-email"
                    type="email"
                    autoComplete="email"
                    placeholder="admin@example.com"
                    {...form.register('email')}
                  />
                </div>
                {form.formState.errors.email && (
                  <p className="text-xs text-danger">{form.formState.errors.email.message}</p>
                )}
              </div>

              <div className="space-y-1.5">
                <Label htmlFor="admin-password">{t('login.k009')}</Label>
                <div className="admin-login-field">
                  <LockKeyhole aria-hidden="true" />
                  <Input
                    id="admin-password"
                    type={showPassword ? 'text' : 'password'}
                    autoComplete="current-password"
                    placeholder={t('login.k010')}
                    {...form.register('password')}
                  />
                  <button
                    type="button"
                    className="admin-login-reveal"
                    aria-label={showPassword ? t('login.k031') : t('login.k030')}
                    aria-pressed={showPassword}
                    onClick={() => setShowPassword((prev) => !prev)}
                  >
                    {showPassword ? <EyeOff /> : <Eye />}
                  </button>
                </div>
                {form.formState.errors.password && (
                  <p className="text-xs text-danger">{form.formState.errors.password.message}</p>
                )}
              </div>

              {!isInjectedSecurePath && (
                <div className="space-y-1.5">
                  <Label htmlFor="admin-secure-path">{t('login.k011')}</Label>
                  <Input
                    id="admin-secure-path"
                    placeholder="admin"
                    className="font-mono"
                    {...form.register('securePath')}
                  />
                  {form.formState.errors.securePath && (
                    <p className="text-xs text-danger">{form.formState.errors.securePath.message}</p>
                  )}
                </div>
              )}

              <CaptchaWidget ref={captchaRef} config={captchaConfig} v3Action="login" />

              <Button type="submit" size="lg" className="w-full mt-2" disabled={loginMutation.isPending || !siteNameQuery.isSuccess}>
                {loginMutation.isPending ? t('login.k012') : siteNameQuery.isPending ? t('common.loading') : t('login.k013')}
                {!loginMutation.isPending && <ArrowRight className="h-4 w-4" aria-hidden="true" />}
              </Button>
            </form>
          )}
        </section>
      </main>

      <footer className="admin-login-footer">
        {siteName ? `${siteName} Admin Console` : ''}
      </footer>
    </div>
  );
}
