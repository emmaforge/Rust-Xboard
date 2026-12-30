import { useMutation, useQuery } from '@tanstack/react-query';
import { Link, useNavigate } from '@tanstack/react-router';
import { type FormEvent, useEffect, useMemo, useRef, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope } from '@/api/client';
import { CaptchaWidget, type CaptchaWidgetHandle } from '@/components/CaptchaWidget';
import { AuthShell } from '@/components/layout/AuthShell';
import { captchaRequestFields, resolveCaptchaConfig } from '@/lib/captcha';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

export function ForgotPasswordPage() {
  const { t } = useI18n();
  const navigate = useNavigate();
  const toast = useToast();

  const [email, setEmail] = useState('');
  const [emailCode, setEmailCode] = useState('');
  const [password, setPassword] = useState('');
  const [confirmPassword, setConfirmPassword] = useState('');
  const [cooldown, setCooldown] = useState(0);
  const captchaRef = useRef<CaptchaWidgetHandle>(null);
  const sendingRef = useRef(false);

  const guestConfig = useQuery({
    queryKey: ['guest', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 30_000,
  });

  useEffect(() => {
    if (cooldown <= 0) return;
    const timer = window.setInterval(() => {
      setCooldown((prev) => (prev > 0 ? prev - 1 : 0));
    }, 1000);
    return () => window.clearInterval(timer);
  }, [cooldown]);

  // Same captcha gate as the register page: `sendEmailVerify` verifies a
  // token whenever captcha is enabled. The reset itself (`forget`) does
  // not call captcha, so only the send-code call carries a token.
  const captcha = useMemo(
    () => resolveCaptchaConfig(guestConfig.data),
    [guestConfig.data],
  );

  const sendCodeMutation = useMutation({
    mutationFn: async (token: string | null) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/comm/sendEmailVerify', {
          body: {
            email: email.trim(),
            purpose: 'reset',
            ...captchaRequestFields(captcha.type, token),
          },
        }),
      ),
    onSuccess: () => {
      setCooldown(60);
      toast.success(t('auth.codeSent'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'));
    },
    // Tokens are single-use; reset the widget for a fresh challenge.
    onSettled: () => captchaRef.current?.reset(),
  });

  const handleSendCode = async () => {
    if (sendingRef.current || sendCodeMutation.isPending) return;
    sendingRef.current = true;
    try {
      await handleSendCodeInner();
    } finally {
      sendingRef.current = false;
    }
  };

  const handleSendCodeInner = async () => {
    // G-M1: same config-error block as the login page (P3-M3) — the
    // guest config failed to load, so `captcha.enabled` is unknown;
    // sending now would go out with no token and fail with a bare
    // captcha error. Block until the config loads (retry above).
    // (`forget` itself needs no captcha, but it is unreachable
    // without the send-code step when captcha is on.)
    if ((guestConfig.isError || guestConfig.isLoading)) return;
    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email.trim())) {
      toast.error(t('auth.emailPlaceholder'));
      return;
    }
    if (!captcha.enabled) {
      sendCodeMutation.mutate(null);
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
    sendCodeMutation.mutate(token);
  };

  const resetMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/forget', {
          body: {
            email: email.trim(),
            email_code: emailCode.trim(),
            password,
          },
        }),
      ),
    onSuccess: () => {
      toast.success(t('auth.resetSuccess'));
      void navigate({ to: '/login' });
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Reset failed'));
    },
  });

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    // G-M1: same config-error block as above — without the guest
    // config the send-code step is blocked, so the reset is
    // unreachable in the normal flow; block here too rather than
    // letting the form submit into a dead end.
    if (resetMutation.isPending) return;
    if ((guestConfig.isError || guestConfig.isLoading)) return;
    if (password !== confirmPassword) {
      toast.error(t('auth.passwordMismatch'));
      return;
    }
    resetMutation.mutate();
  };

  return (
    <AuthShell
      appDescription={guestConfig.data?.app_description}
      logo={guestConfig.data?.logo}
      appName={guestConfig.data?.app_name}
      background={guestConfig.data?.frontend_background_url}
      backgroundMobile={guestConfig.data?.frontend_background_url_mobile}
      loading={guestConfig.isLoading}
      configReady={guestConfig.isSuccess}
    >
      <div className="mb-7">
        <h1 className="text-2xl sm:text-[1.75rem] font-bold tracking-tight text-foreground">
          {t('auth.forgotTitle')}
        </h1>
        <p className="mt-1.5 text-sm text-secondary leading-relaxed">{t('auth.forgotSubtitle')}</p>
      </div>

      {/* G-M1: same config-load failure banner as the login page
          (P3-M3) — without the guest config the page cannot tell
          whether human verification is required. Show the failure
          with a retry and block both submits until it loads. */}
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

      <form onSubmit={handleSubmit} className="space-y-4">
        <div className="space-y-1.5">
          <Label htmlFor="forgot-email">{t('auth.email')}</Label>
          <Input
            id="forgot-email"
            type="email"
            autoComplete="email"
            required
            value={email}
            onChange={(e) => { setEmail(e.target.value); setCooldown(0); }}
            placeholder={t('auth.emailPlaceholder')}
          />
        </div>

        <div className="space-y-1.5">
          <Label htmlFor="forgot-code">{t('auth.emailCode')}</Label>
          <div className="flex items-center gap-2">
            <Input
              id="forgot-code"
              required
              value={emailCode}
              onChange={(e) => setEmailCode(e.target.value)}
              placeholder={t('auth.emailCodePlaceholder')}
              className="flex-1 tabular-nums"
            />
            <Button
              type="button"
              variant="outline"
              disabled={!email.trim() || cooldown > 0 || sendCodeMutation.isPending || (guestConfig.isError || guestConfig.isLoading)}
              onClick={() => void handleSendCode()}
              className="shrink-0 tabular-nums"
            >
              {cooldown > 0 ? t('auth.resendIn', { sec: cooldown }) : t('auth.sendCode')}
            </Button>
          </div>
        </div>

        <div className="space-y-1.5">
          <Label htmlFor="forgot-password">{t('auth.newPassword')}</Label>
          <Input
            id="forgot-password"
            type="password"
            autoComplete="new-password"
            minLength={8}
            required
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            placeholder={t('auth.passwordPlaceholder')}
          />
        </div>

        <div className="space-y-1.5">
          <Label htmlFor="forgot-confirm">{t('auth.confirmPassword')}</Label>
          <Input
            id="forgot-confirm"
            type="password"
            autoComplete="new-password"
            minLength={8}
            required
            value={confirmPassword}
            onChange={(e) => setConfirmPassword(e.target.value)}
            placeholder={t('auth.passwordPlaceholder')}
          />
        </div>

        {captcha.enabled && <CaptchaWidget ref={captchaRef} config={captcha} />}

        <Button
          type="submit"
          className="w-full"
          disabled={resetMutation.isPending || (guestConfig.isError || guestConfig.isLoading)}
        >
          {t('auth.resetBtn')}
        </Button>
      </form>

      <div className="mt-6 border-t border-border pt-5 text-center text-sm text-secondary">
        <Link to="/login" className="font-medium text-brand hover:underline">
          {t('auth.goLogin')}
        </Link>
      </div>
    </AuthShell>
  );
}
