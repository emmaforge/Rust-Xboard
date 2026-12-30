import { useMutation, useQuery } from '@tanstack/react-query';
import { Link, useNavigate } from '@tanstack/react-router';
import { type FormEvent, useEffect, useMemo, useRef, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope } from '@/api/client';
import { CaptchaWidget, type CaptchaWidgetHandle } from '@/components/CaptchaWidget';
import { AuthShell } from '@/components/layout/AuthShell';
import { captchaRequestFields, resolveCaptchaConfig } from '@/lib/captcha';
import { isSafeHttpsUrl } from '@/lib/safeUrl';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useAuth } from '@/providers/auth';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

export function RegisterPage() {
  const { t } = useI18n();
  const { setAuthFromResponse } = useAuth();
  const navigate = useNavigate();
  const toast = useToast();

  const [emailInput, setEmailInput] = useState('');
  const [selectedSuffix, setSelectedSuffix] = useState('');
  const [emailCode, setEmailCode] = useState('');
  const [password, setPassword] = useState('');
  const [confirmPassword, setConfirmPassword] = useState('');
  const [inviteCode, setInviteCode] = useState('');
  const [cooldown, setCooldown] = useState(0);
  const captchaRef = useRef<CaptchaWidgetHandle>(null);

  const guestConfig = useQuery({
    queryKey: ['guest', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 30_000,
  });

  const whitelistSuffixes = useMemo(() => {
    const raw = guestConfig.data?.email_whitelist_suffix;
    if (!Array.isArray(raw)) return null;
    const cleaned = raw.map((s) => s.trim().replace(/^@/, '')).filter(Boolean);
    return cleaned.length > 0 ? cleaned : null;
  }, [guestConfig.data]);

  useEffect(() => {
    if (whitelistSuffixes && !selectedSuffix) {
      setSelectedSuffix(whitelistSuffixes[0] ?? '');
    }
  }, [whitelistSuffixes, selectedSuffix]);

  // Auto-fill `?code=` invitation parameter and record PV
  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const urlCode = params.get('code')?.trim();
    if (!urlCode) return;
    setInviteCode(urlCode);
    void apiClient
      .POST('/api/v1/passport/comm/pv', { body: { invite_code: urlCode } })
      .catch(() => undefined);
  }, []);

  // 60-second verification code countdown timer
  useEffect(() => {
    if (cooldown <= 0) return;
    const timer = window.setInterval(() => {
      setCooldown((prev) => (prev > 0 ? prev - 1 : 0));
    }, 1000);
    return () => window.clearInterval(timer);
  }, [cooldown]);

  const resolvedEmail = useMemo(() => {
    const trimmed = emailInput.trim();
    if (!whitelistSuffixes) return trimmed;
    const localPart = trimmed.split('@')[0] ?? '';
    return localPart && selectedSuffix ? `${localPart}@${selectedSuffix}` : '';
  }, [emailInput, whitelistSuffixes, selectedSuffix]);

  // Round-8 C8-P2-11: changing the email resets the resend
  // cooldown (the code was sent to the old address).
  const prevEmailRef = useRef(resolvedEmail);
  useEffect(() => {
    if (prevEmailRef.current !== resolvedEmail) {
      prevEmailRef.current = resolvedEmail;
      setCooldown(0);
    }
  }, [resolvedEmail]);

  const isEmailVerify = guestConfig.data?.is_email_verify === 1;
  const isInviteForce = guestConfig.data?.is_invite_force === 1;

  // Captcha placement rule — one challenge per registration flow:
  // - email verification ON: the widget sits at the "send code" button and
  //   the token goes with `sendEmailVerify`; the backend skips captcha on
  //   `register` (the one-time email code is itself the credential), so the
  //   submit sends no token.
  // - email verification OFF: there is no send-code step, so the widget sits
  //   at the register button and the token goes with `register`.
  const captcha = useMemo(
    () => resolveCaptchaConfig(guestConfig.data),
    [guestConfig.data],
  );

  const sendCodeMutation = useMutation({
    mutationFn: async (token: string | null) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/comm/sendEmailVerify', {
          body: {
            email: resolvedEmail,
            purpose: 'register',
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
    // Tokens are single-use: the backend has consumed (or rejected) this
    // one, so reset the widget for a fresh challenge before the next call.
    onSettled: () => captchaRef.current?.reset(),
  });

  const registerMutation = useMutation({
    mutationFn: async (token: string | null) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/passport/auth/register', {
          body: {
            email: resolvedEmail,
            password,
            email_code: emailCode.trim() || null,
            invite_code: inviteCode.trim() || null,
            ...captchaRequestFields(captcha.type, token),
          },
        }),
      ),
    onSuccess: (authData) => {
      setAuthFromResponse(authData);
      void navigate({ to: '/dashboard' });
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? t(err.message) : t('Register failed'));
    },
    onSettled: () => captchaRef.current?.reset(),
  });

  // The backend verifies a captcha token on both calls above whenever
  // captcha is enabled; without a token it answers 400001. Returns the
  // solved token, or null after warning the user (caller must abort).
  const obtainCaptchaToken = async (): Promise<string | null> => {
    if (!captcha.enabled) return null;
    if (!captcha.type || !captcha.siteKey) {
      toast.error(t('auth.captchaNotConfigured'));
      return null;
    }
    const token = await captchaRef.current?.getToken();
    if (!token) {
      toast.error(t('auth.captchaRequired'));
      return null;
    }
    return token;
  };

  const sendingRef = useRef(false);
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
    if ((guestConfig.isError || guestConfig.isLoading)) return;
    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(resolvedEmail)) {
      toast.error(t('auth.emailPlaceholder'));
      return;
    }
    const token = await obtainCaptchaToken();
    if (captcha.enabled && !token) return;
    sendCodeMutation.mutate(token);
  };

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (sendingRef.current || registerMutation.isPending) return;
    sendingRef.current = true;
    try {
      await handleSubmitInner();
    } finally {
      sendingRef.current = false;
    }
  };

  const handleSubmitInner = async () => {
    // G-M1: same config-error block as above.
    if ((guestConfig.isError || guestConfig.isLoading)) return;
    if (password !== confirmPassword) {
      toast.error(t('auth.passwordMismatch'));
      return;
    }
    // Email verification ON: the challenge already happened at send-code
    // and the backend skips captcha on register — submit without a token.
    if (isEmailVerify) {
      registerMutation.mutate(null);
      return;
    }
    const token = await obtainCaptchaToken();
    if (captcha.enabled && !token) return;
    registerMutation.mutate(token);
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
          {t('auth.registerTitle')}
        </h1>
        <p className="mt-1.5 text-sm text-secondary leading-relaxed">
          {t('auth.registerSubtitle')}
        </p>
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
          <Label htmlFor="reg-email">{t('auth.email')}</Label>
          {whitelistSuffixes ? (
            <div className="flex items-center gap-2">
              <Input
                id="reg-email"
                required
                value={emailInput}
                onChange={(e) => setEmailInput(e.target.value.replace(/@.*/, ''))}
                placeholder="username"
                className="flex-1"
              />
              <select
                value={selectedSuffix}
                onChange={(e) => setSelectedSuffix(e.target.value)}
                className="h-10.5 rounded-xl border border-border bg-surface px-3 text-sm text-foreground focus:border-brand focus:outline-none focus:ring-3 focus:ring-brand/15"
              >
                {whitelistSuffixes.map((suffix) => (
                  <option key={suffix} value={suffix}>
                    @{suffix}
                  </option>
                ))}
              </select>
            </div>
          ) : (
            <Input
              id="reg-email"
              type="email"
              autoComplete="email"
              required
              value={emailInput}
              onChange={(e) => setEmailInput(e.target.value)}
              placeholder={t('auth.emailPlaceholder')}
            />
          )}
        </div>

        {isEmailVerify && (
          <div className="space-y-1.5">
            <Label htmlFor="reg-code">{t('auth.emailCode')}</Label>
            <div className="flex items-center gap-2">
              <Input
                id="reg-code"
                required
                value={emailCode}
                onChange={(e) => setEmailCode(e.target.value)}
                placeholder={t('auth.emailCodePlaceholder')}
                className="flex-1 tabular-nums"
              />
              <Button
                type="button"
                variant="outline"
                disabled={!resolvedEmail || cooldown > 0 || sendCodeMutation.isPending || (guestConfig.isError || guestConfig.isLoading)}
                onClick={() => void handleSendCode()}
                className="shrink-0 tabular-nums"
              >
                {cooldown > 0 ? t('auth.resendIn', { sec: cooldown }) : t('auth.sendCode')}
              </Button>
            </div>
          </div>
        )}

        {isEmailVerify && captcha.enabled && (
          <CaptchaWidget ref={captchaRef} config={captcha} />
        )}

        <div className="space-y-1.5">
          <Label htmlFor="reg-password">{t('auth.password')}</Label>
          <Input
            id="reg-password"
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
          <Label htmlFor="reg-confirm">{t('auth.confirmPassword')}</Label>
          <Input
            id="reg-confirm"
            type="password"
            autoComplete="new-password"
            minLength={8}
            required
            value={confirmPassword}
            onChange={(e) => setConfirmPassword(e.target.value)}
            placeholder={t('auth.passwordPlaceholder')}
          />
        </div>

        <div className="space-y-1.5">
          <Label htmlFor="reg-invite">
            {isInviteForce ? t('auth.inviteCodeRequired') : t('auth.inviteCodeOptional')}
          </Label>
          <Input
            id="reg-invite"
            required={isInviteForce}
            value={inviteCode}
            onChange={(e) => setInviteCode(e.target.value)}
            placeholder={t('auth.inviteCode')}
          />
        </div>

        {!isEmailVerify && captcha.enabled && (
          <CaptchaWidget ref={captchaRef} config={captcha} />
        )}

        <Button
          type="submit"
          className="w-full"
          disabled={registerMutation.isPending || (guestConfig.isError || guestConfig.isLoading)}
        >
          {t('auth.registerBtn')}
        </Button>

        {guestConfig.data?.tos_url && isSafeHttpsUrl(guestConfig.data.tos_url) && (
          <p className="text-center text-xs text-muted">
            <a
              href={guestConfig.data.tos_url}
              target="_blank"
              rel="noreferrer"
              className="hover:text-brand underline underline-offset-2"
            >
              {t('auth.agreeTos')}
            </a>
          </p>
        )}
      </form>

      <div className="mt-6 border-t border-border pt-5 text-center text-sm text-secondary">
        <span>{t('auth.hasAccount')} </span>
        <Link to="/login" className="font-medium text-brand hover:underline">
          {t('auth.goLogin')}
        </Link>
      </div>
    </AuthShell>
  );
}
