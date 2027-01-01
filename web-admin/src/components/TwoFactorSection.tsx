import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Copy, QrCode, ShieldCheck, ShieldOff } from 'lucide-react';
import { useEffect, useId, useRef, useState } from 'react';
import { ApiRequestError, adminPathParams, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/controls';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { t } from '@/i18n';
import { copyTextToClipboard } from '@/lib/clipboard';
import { useWriteLock } from '@/lib/use-write-lock';
import { useToast } from '@/providers/toast';

function errorMessage(err: unknown): string {
  if (err instanceof ApiRequestError) return err.message;
  if (err instanceof Error) return err.message;
  return t('settings.k132');
}

/** Admin two-factor authentication (TOTP) setup / status / disable block. */
export function TwoFactorSection() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const fieldId = useId();
  const { runWrite } = useWriteLock();
  const copyReset = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(copyReset.current), []);
  const [setupData, setSetupData] = useState<{
    mode: 'setup' | 'view';
    otpauth_url: string;
    qr_svg: string;
    secret: string;
  } | null>(null);
  const [confirmCode, setConfirmCode] = useState('');
  const [confirmPassword, setConfirmPassword] = useState('');
  const [recoveryCodes, setRecoveryCodes] = useState<string[] | null>(null);
  const [copied, setCopied] = useState(false);
  const [disablePassword, setDisablePassword] = useState('');
  const [disableCode, setDisableCode] = useState('');
  const [showDisable, setShowDisable] = useState(false);
  const [setupPassword, setSetupPassword] = useState('');
  const [setupCode, setSetupCode] = useState('');
  const [reenablePassword, setReenablePassword] = useState('');
  const [reenableCode, setReenableCode] = useState('');
  const [showRebind, setShowRebind] = useState(false);
  const [rebindPassword, setRebindPassword] = useState('');
  const [rebindCode, setRebindCode] = useState('');
  const [showViewQr, setShowViewQr] = useState(false);
  const [showUnbind, setShowUnbind] = useState(false);
  const [unbindPassword, setUnbindPassword] = useState('');
  const [unbindCode, setUnbindCode] = useState('');
  // Site-wide master switch (`admin_two_factor_enabled`): flipping it
  // only gates the feature for the whole site — it never enables any
  // single admin's binding. It lives here, next to the per-admin
  // section, so the two can never be mistaken for each other.
  const [globalSwitchTarget, setGlobalSwitchTarget] = useState<boolean | null>(null);
  const [globalSwitchPassword, setGlobalSwitchPassword] = useState('');
  const [globalSwitchCode, setGlobalSwitchCode] = useState('');

  const statusQuery = useQuery({
    queryKey: ['admin', 'twoFactor', 'status'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/twoFactor/status', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const setupMutation = useMutation({
    mutationFn: async (input: { password?: string; verification_token?: string } = {}) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/twoFactor/setup', {
          params: { path: adminPathParams() },
          body: input,
        }),
      ),
    onSuccess: (data, input) => {
      setSetupData({ ...data, mode: input.verification_token ? 'view' : 'setup' });
      setConfirmCode('');
      setRecoveryCodes(null);
      setSetupPassword('');
      setSetupCode('');
      setShowViewQr(false);
    },
    onError: (err) => toast.error(errorMessage(err)),
  });

  const globalSwitchMutation = useMutation({
    mutationFn: async (input: { enabled: boolean; password: string; verification_token?: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/twoFactor/global', {
          params: { path: adminPathParams() },
          body: input,
        }),
      ),
    onSuccess: () => {
      setGlobalSwitchTarget(null);
      setGlobalSwitchPassword('');
      setGlobalSwitchCode('');
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      void queryClient.invalidateQueries({ queryKey: ['admin', 'twoFactor', 'status'] });
      toast.success(t('settings.k001'));
    },
    onError: (err) => toast.error(errorMessage(err)),
  });

  const confirmMutation = useMutation({
    mutationFn: async (input: { code: string; password: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/twoFactor/confirm', {
          params: { path: adminPathParams() },
          body: { verification_token: input.code, password: input.password },
        }),
      ),
    onSuccess: (data) => {
      // Re-enabling a previous binding returns no new recovery codes:
      // the old ones stay valid, so there is nothing new to save.
      if (data.recovery_codes.length === 0) {
        setRecoveryCodes(null);
        toast.success(t('settings.k135'));
      } else {
        setRecoveryCodes(data.recovery_codes);
        toast.success(t('settings.k130'));
      }
      setSetupData(null);
      setConfirmPassword('');
      setConfirmCode('');
      setCopied(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'twoFactor', 'status'] });
    },
    onError: (err) => toast.error(errorMessage(err)),
  });

  // Re-enable is the single enable path for a stored binding: login
  // password + current code from the authenticator (same bar as
  // disable / re-bind). The old code-only shortcut is gone.
  const reenableMutation = useMutation({
    mutationFn: async (input: { password: string; verification_token: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/twoFactor/reenable', {
          params: { path: adminPathParams() },
          body: input,
        }),
      ),
    onSuccess: () => {
      setReenableCode('');
      setReenablePassword('');
      toast.success(t('settings.k142'));
      void queryClient.invalidateQueries({ queryKey: ['admin', 'twoFactor', 'status'] });
    },
    onError: (err) => toast.error(errorMessage(err)),
  });

  const rebindMutation = useMutation({
    mutationFn: async (input: { password: string; verification_token: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/twoFactor/rebind', {
          params: { path: adminPathParams() },
          body: input,
        }),
      ),
    onSuccess: (data) => {
      setSetupData({ ...data, mode: 'setup' });
      setConfirmCode('');
      setRecoveryCodes(null);
      setShowRebind(false);
      setRebindPassword('');
      setRebindCode('');
    },
    onError: (err) => toast.error(errorMessage(err)),
  });

  const disableMutation = useMutation({
    mutationFn: async (input: { password: string; verification_token: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/twoFactor/disable', {
          params: { path: adminPathParams() },
          body: input,
        }),
      ),
    onSuccess: () => {
      setShowDisable(false);
      setDisablePassword('');
      setDisableCode('');
      toast.success(t('settings.k131'));
      void queryClient.invalidateQueries({ queryKey: ['admin', 'twoFactor', 'status'] });
    },
    onError: (err) => toast.error(errorMessage(err)),
  });

  // True unbind: deletes the secret and all recovery codes (unlike
  // disable, which keeps the binding for re-enable). Available
  // whenever a binding exists, enabled or not.
  const unbindMutation = useMutation({
    mutationFn: async (input: { password: string; verification_token: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/twoFactor/unbind', {
          params: { path: adminPathParams() },
          body: input,
        }),
      ),
    onSuccess: () => {
      setShowUnbind(false);
      setUnbindPassword('');
      setUnbindCode('');
      toast.success(t('settings.k170'));
      void queryClient.invalidateQueries({ queryKey: ['admin', 'twoFactor', 'status'] });
    },
    onError: (err) => toast.error(errorMessage(err)),
  });

  const busy = setupMutation.isPending || globalSwitchMutation.isPending ||
    confirmMutation.isPending || reenableMutation.isPending || rebindMutation.isPending ||
    disableMutation.isPending || unbindMutation.isPending;
  const status = statusQuery.data;
  const enabled = status?.enabled === true;
  const globallyEnabled = status?.globally_enabled === true;
  const hasBinding = status?.has_binding === true;

  const copyAllRecoveryCodes = async () => {
    if (!recoveryCodes) return;
    const ok = await copyTextToClipboard(recoveryCodes.join('\n'));
    if (ok) {
      setCopied(true);
      window.clearTimeout(copyReset.current);
      copyReset.current = window.setTimeout(() => setCopied(false), 2000);
    } else {
      toast.error(t('settings.k102'));
    }
  };

  const copyManualSecret = async () => {
    if (!setupData) return;
    const ok = await copyTextToClipboard(setupData.secret);
    if (ok) {
      toast.success(t('settings.k101'));
    } else {
      toast.error(t('settings.k102'));
    }
  };

  return (
    <section aria-label={t('settings.k112')} className="space-y-4 border-t border-border pt-4">
      <div className="flex items-center gap-2">
        {enabled ? (
          <ShieldCheck className="h-4 w-4 text-emerald-500" />
        ) : (
          <ShieldOff className="h-4 w-4 text-muted" />
        )}
        <h3 className="text-sm font-semibold">{t('settings.k112')}</h3>
        <span className="rounded-full bg-subtle px-2 py-0.5 text-[11px] text-muted">
          {statusQuery.isLoading
            ? '…'
            : !status
              ? t('common.unknown')
              : enabled
              ? t('settings.k115')
              : hasBinding
                ? t('settings.k136')
                : t('settings.k114')}
        </span>
      </div>

      {statusQuery.isError ? (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-border bg-subtle p-4">
          <p role="alert" className="text-xs text-danger">{t(status ? 'settings.twoFactor.cachedError' : 'common.loadFailed')}</p>
          <Button type="button" variant="outline" disabled={busy || statusQuery.isFetching} onClick={() => void statusQuery.refetch()}>
            {t('common.refresh')}
          </Button>
        </div>
      ) : null}
      <fieldset disabled={busy || !statusQuery.isSuccess || statusQuery.isFetching} className="min-w-0 space-y-4">
      {!globallyEnabled && !statusQuery.isLoading && !statusQuery.isError && (
        <p className="text-xs text-muted">{t('settings.k113')}</p>
      )}

      <div className="space-y-2">
        <div className="flex flex-wrap items-center gap-2">
          <Switch
            aria-label={t('settings.k165')}
            checked={globallyEnabled}
            disabled={!statusQuery.isSuccess}
            onCheckedChange={(v) =>
              setGlobalSwitchTarget(v === globallyEnabled ? null : v)
            }
          />
          <span className="text-xs font-medium">{t('settings.k165')}</span>
        </div>
        <p className="text-xs text-muted">{t('settings.k166')}</p>
      </div>

      {globalSwitchTarget !== null && (
        <div className="space-y-3 rounded-lg border border-border bg-subtle p-4">
          <p className="text-xs text-muted">
            {globalSwitchTarget ? t('settings.k144') : t('settings.k145')}
          </p>
          <div className="flex flex-wrap items-end gap-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-globalSwitchPassword`}>{t('settings.k128')}</Label>
              <Input id={`${fieldId}-globalSwitchPassword`}
                type="password"
                autoComplete="current-password"
                value={globalSwitchPassword}
                onChange={(e) => setGlobalSwitchPassword(e.target.value)}
              />
            </div>
            {!globalSwitchTarget && (
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-globalSwitchCode`}>{t('settings.k120')}</Label>
                <Input id={`${fieldId}-globalSwitchCode`}
                  inputMode="numeric"
                  autoComplete="one-time-code"
                  placeholder="123456"
                  maxLength={6}
                  value={globalSwitchCode}
                  onChange={(e) =>
                    setGlobalSwitchCode(e.target.value.replace(/\D/g, '').slice(0, 6))
                  }
              />
              </div>
            )}
            <Button
              type="button"
              disabled={
                globalSwitchPassword.length === 0 || globalSwitchMutation.isPending
              }
              onClick={() =>
                void runWrite(() => globalSwitchMutation.mutateAsync({
                  enabled: globalSwitchTarget,
                  password: globalSwitchPassword,
                  verification_token: globalSwitchCode || undefined,
                }))
              }
            >
              <span>{t('settings.k146')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              onClick={() => {
                setGlobalSwitchTarget(null);
                setGlobalSwitchPassword('');
                setGlobalSwitchCode('');
              }}
            >
              <span>{t('settings.k133')}</span>
            </Button>
          </div>
        </div>
      )}

      {globallyEnabled && !enabled && !setupData && !recoveryCodes && (
        <div className="space-y-3">
          {hasBinding ? (
            <>
              <p className="text-xs text-muted">{t('settings.k137')}</p>
              <div className="flex flex-wrap items-end gap-2">
                <div className="space-y-1.5">
                  <Label htmlFor={`${fieldId}-reenablePassword`}>{t('settings.k128')}</Label>
                  <Input id={`${fieldId}-reenablePassword`}
                    type="password"
                    autoComplete="current-password"
                    value={reenablePassword}
                    onChange={(e) => setReenablePassword(e.target.value)}
              />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor={`${fieldId}-reenableCode`}>{t('settings.k120')}</Label>
                  <Input id={`${fieldId}-reenableCode`}
                    inputMode="numeric"
                    autoComplete="one-time-code"
                    placeholder="123456"
                    maxLength={6}
                    value={reenableCode}
                    onChange={(e) => setReenableCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
              />
                </div>
                <Button
                  type="button"
                  disabled={
                    reenablePassword.length === 0 ||
                    reenableCode.length !== 6 ||
                    reenableMutation.isPending
                  }
                  onClick={() =>
                    void runWrite(() => reenableMutation.mutateAsync({
                      password: reenablePassword,
                      verification_token: reenableCode,
                    }))
                  }
                >
                  {t('settings.k138')}
                </Button>
                <Button type="button" variant="danger" onClick={() => setShowUnbind(true)}>
                  {t('settings.k171')}
                </Button>
              </div>
            </>
          ) : (
            <>
              <p className="text-xs text-muted">{t('settings.k116')}</p>
              <div className="flex flex-wrap items-end gap-2">
                <div className="space-y-1.5">
                  <Label htmlFor={`${fieldId}-setupPassword`}>{t('settings.k128')}</Label>
                  <Input id={`${fieldId}-setupPassword`}
                    type="password"
                    autoComplete="current-password"
                    value={setupPassword}
                    onChange={(e) => setSetupPassword(e.target.value)}
              />
                </div>
                <Button
                  type="button"
                  variant="outline"
                  disabled={setupPassword.length === 0 || setupMutation.isPending}
                  onClick={() => void runWrite(() => setupMutation.mutateAsync({ password: setupPassword }))}
                >
                  <QrCode className="h-4 w-4" />
                  <span>{t('settings.k117')}</span>
                </Button>
              </div>
            </>
          )}
        </div>
      )}

      {setupData && (
        <div className="space-y-3">
          <p className="text-xs text-muted">{t('settings.k118')}</p>
          <div className="w-44 rounded-lg border border-border bg-white p-2 [&>svg]:h-full [&>svg]:w-full">
            {/* QR SVG generated server-side by the qrcode crate from the
                otpauth URL — computed path data only, never user HTML, so
                there is no stored-XSS vector here. Do not "fix" this by
                removing the QR. */}
            <div dangerouslySetInnerHTML={{ __html: setupData.qr_svg }} />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor={`${fieldId}-setupData-secret`}>{t('settings.k119')}</Label>
            <div className="flex items-center gap-2">
              <Input id={`${fieldId}-setupData-secret`} className="font-mono" readOnly value={setupData.secret}
              />
              <Button
                type="button"
                variant="outline"
                size="sm"
                aria-label={t('settings.twoFactor.copySecret')}
                onClick={() => void copyManualSecret()}
              >
                <Copy className="h-4 w-4" />
              </Button>
            </div>
          </div>
          {setupData.mode === 'setup' && (
          <div className="flex flex-wrap items-end gap-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-confirmCode`}>{t('settings.k120')}</Label>
              <Input id={`${fieldId}-confirmCode`}
                inputMode="numeric"
                autoComplete="one-time-code"
                placeholder="123456"
                maxLength={6}
                value={confirmCode}
                onChange={(e) => setConfirmCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-confirmPassword`}>{t('settings.k128')}</Label>
              <Input id={`${fieldId}-confirmPassword`}
                type="password"
                autoComplete="current-password"
                value={confirmPassword}
                onChange={(e) => setConfirmPassword(e.target.value)}
              />
            </div>
            <Button
              type="button"
              disabled={
                confirmCode.length !== 6 || !confirmPassword || confirmMutation.isPending
              }
              onClick={() =>
                void runWrite(() => confirmMutation.mutateAsync({ code: confirmCode, password: confirmPassword }))
              }
            >
              {t('settings.k121')}
            </Button>
          </div>
          )}
          <Button type="button" variant="outline" onClick={() => {
            setSetupData(null);
            setConfirmCode('');
            setConfirmPassword('');
          }}>
            {t(setupData.mode === 'view' ? 'common.close' : 'settings.twoFactor.restart')}
          </Button>
        </div>
      )}

      {recoveryCodes && (
        <div className="space-y-3 rounded-lg border border-amber-500/40 bg-amber-500/10 p-4">
          <p className="text-xs font-medium text-amber-700 dark:text-amber-300">
            {t('settings.k122')}
          </p>
          <div className="grid grid-cols-2 gap-2 font-mono text-sm sm:grid-cols-5">
            {recoveryCodes.map((code) => (
              <span key={code} className="rounded bg-surface px-2 py-1 text-center">
                {code}
              </span>
            ))}
          </div>
          <div className="flex gap-2">
            <Button type="button" variant="outline" size="sm" onClick={() => void copyAllRecoveryCodes()}>
              {copied ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
              <span>{copied ? t('settings.k124') : t('settings.k123')}</span>
            </Button>
            <Button type="button" size="sm" onClick={() => setRecoveryCodes(null)}>
              {t('settings.k125')}
            </Button>
          </div>
        </div>
      )}

      {enabled && (
        <div className="space-y-3">
          <p className="text-xs text-muted">
            {t('settings.k126', { count: status?.unused_recovery_codes ?? 0 })}
          </p>
          {!setupData && !showDisable && !showRebind && !showViewQr && !showUnbind && (
            <div className="flex flex-wrap gap-2">
              <Button type="button" variant="outline" onClick={() => setShowDisable(true)}>
                {t('settings.k127')}
              </Button>
              <Button type="button" variant="outline" onClick={() => setShowRebind(true)}>
                {t('settings.k139')}
              </Button>
              <Button type="button" variant="outline" onClick={() => setShowViewQr(true)}>
                <QrCode className="h-4 w-4" />
                <span>{t('settings.k169')}</span>
              </Button>
              <Button type="button" variant="danger" onClick={() => setShowUnbind(true)}>
                {t('settings.k171')}
              </Button>
            </div>
          )}
          {showViewQr && !setupData && (
            <div className="space-y-3 rounded-lg border border-border p-4">
              <p className="text-xs text-muted">{t('settings.k143')}</p>
              <div className="flex flex-wrap items-end gap-2">
                <div className="space-y-1.5">
                  <Label htmlFor={`${fieldId}-setupPassword`}>{t('settings.k128')}</Label>
                  <Input id={`${fieldId}-setupPassword`}
                    type="password"
                    autoComplete="current-password"
                    value={setupPassword}
                    onChange={(e) => setSetupPassword(e.target.value)}
              />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor={`${fieldId}-setupCode`}>{t('settings.k120')}</Label>
                  <Input id={`${fieldId}-setupCode`}
                    inputMode="numeric"
                    autoComplete="one-time-code"
                    placeholder="123456"
                    maxLength={6}
                    value={setupCode}
                    onChange={(e) => setSetupCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
              />
                </div>
                <Button
                  type="button"
                  variant="outline"
                  disabled={
                    setupPassword.length === 0 ||
                    setupCode.length !== 6 ||
                    setupMutation.isPending
                  }
                  onClick={() =>
                    void runWrite(() => setupMutation.mutateAsync({
                      password: setupPassword,
                      verification_token: setupCode,
                    }))
                  }
                >
                  <QrCode className="h-4 w-4" />
                  <span>{t('settings.k117')}</span>
                </Button>
                <Button type="button" variant="outline" onClick={() => { setShowViewQr(false); setSetupPassword(''); setSetupCode(''); }}>
                  {t('settings.k133')}
                </Button>
              </div>
            </div>
          )}
          {showDisable && (
            <div className="space-y-3 rounded-lg border border-border p-4">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-disablePassword`}>{t('settings.k128')}</Label>
                <Input id={`${fieldId}-disablePassword`}
                  type="password"
                  autoComplete="current-password"
                  value={disablePassword}
                  onChange={(e) => setDisablePassword(e.target.value)}
              />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-disableCode`}>{t('settings.k120')}</Label>
                <Input id={`${fieldId}-disableCode`}
                  autoComplete="one-time-code"
                  placeholder="123456"
                  value={disableCode}
                  onChange={(e) => setDisableCode(e.target.value)}
              />
              </div>
              <div className="flex gap-2">
                <Button
                  type="button"
                  variant="danger"
                  disabled={
                    !disablePassword || !disableCode || disableMutation.isPending
                  }
                  onClick={() =>
                    void runWrite(() => disableMutation.mutateAsync({
                      password: disablePassword,
                      verification_token: disableCode,
                    }))
                  }
                >
                  {t('settings.k129')}
                </Button>
                <Button type="button" variant="outline" onClick={() => { setShowDisable(false); setDisablePassword(''); setDisableCode(''); }}>
                  {t('settings.k133')}
                </Button>
              </div>
            </div>
          )}
          {showRebind && (
            <div className="space-y-3 rounded-lg border border-border p-4">
              <p className="text-xs font-medium text-amber-700 dark:text-amber-300">
                {t('settings.k140')}
              </p>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-rebindPassword`}>{t('settings.k128')}</Label>
                <Input id={`${fieldId}-rebindPassword`}
                  type="password"
                  autoComplete="current-password"
                  value={rebindPassword}
                  onChange={(e) => setRebindPassword(e.target.value)}
              />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-rebindCode`}>{t('settings.k120')}</Label>
                <Input id={`${fieldId}-rebindCode`}
                  autoComplete="one-time-code"
                  placeholder="123456"
                  value={rebindCode}
                  onChange={(e) => setRebindCode(e.target.value)}
              />
              </div>
              <div className="flex gap-2">
                <Button
                  type="button"
                  variant="danger"
                  disabled={
                    !rebindPassword || !rebindCode || rebindMutation.isPending
                  }
                  onClick={() =>
                    void runWrite(() => rebindMutation.mutateAsync({
                      password: rebindPassword,
                      verification_token: rebindCode,
                    }))
                  }
                >
                  {t('settings.k141')}
                </Button>
                <Button type="button" variant="outline" onClick={() => { setShowRebind(false); setRebindPassword(''); setRebindCode(''); }}>
                  {t('settings.k133')}
                </Button>
              </div>
            </div>
          )}
        </div>
      )}

      {showUnbind && hasBinding && !setupData && !recoveryCodes && (
        <div className="space-y-3 rounded-lg border border-red-500/40 bg-red-500/10 p-4">
          <p className="text-xs font-medium text-red-700 dark:text-red-300">
            {t('settings.k172')}
          </p>
          <div className="flex flex-wrap items-end gap-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-unbindPassword`}>{t('settings.k128')}</Label>
              <Input id={`${fieldId}-unbindPassword`}
                type="password"
                autoComplete="current-password"
                value={unbindPassword}
                onChange={(e) => setUnbindPassword(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-unbindCode`}>{t('settings.k120')}</Label>
              <Input id={`${fieldId}-unbindCode`}
                autoComplete="one-time-code"
                placeholder="123456"
                value={unbindCode}
                onChange={(e) => setUnbindCode(e.target.value)}
              />
            </div>
            <Button
              type="button"
              variant="danger"
              disabled={
                !unbindPassword || !unbindCode || unbindMutation.isPending
              }
              onClick={() =>
                void runWrite(() => unbindMutation.mutateAsync({
                  password: unbindPassword,
                  verification_token: unbindCode,
                }))
              }
            >
              {t('settings.k173')}
            </Button>
            <Button type="button" variant="outline" onClick={() => { setShowUnbind(false); setUnbindPassword(''); setUnbindCode(''); }}>
              {t('settings.k133')}
            </Button>
          </div>
        </div>
      )}
      </fieldset>
    </section>
  );
}
