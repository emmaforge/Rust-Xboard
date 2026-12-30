import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Copy, QrCode, ShieldCheck, ShieldOff } from 'lucide-react';
import { useState } from 'react';
import { ApiRequestError, adminPathParams, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/controls';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { t } from '@/i18n';
import { copyTextToClipboard } from '@/lib/clipboard';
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
  const [setupData, setSetupData] = useState<{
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
    onSuccess: (data) => {
      setSetupData(data);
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
      setSetupData(data);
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

  const status = statusQuery.data;
  const enabled = status?.enabled === true;
  const globallyEnabled = status?.globally_enabled === true;
  const hasBinding = status?.has_binding === true;

  const copyAllRecoveryCodes = async () => {
    if (!recoveryCodes) return;
    const ok = await copyTextToClipboard(recoveryCodes.join('\n'));
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 2000);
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
    <div className="space-y-4 border-t border-border pt-4">
      <div className="flex items-center gap-2">
        {enabled ? (
          <ShieldCheck className="h-4 w-4 text-success" />
        ) : (
          <ShieldOff className="h-4 w-4 text-muted" />
        )}
        <h3 className="text-sm font-semibold">{t('settings.k112')}</h3>
        <span className="rounded-full bg-subtle px-2 py-0.5 text-[11px] text-muted">
          {statusQuery.isLoading
            ? '…'
            : enabled
              ? t('settings.k115')
              : hasBinding
                ? t('settings.k136')
                : t('settings.k114')}
        </span>
      </div>

      {statusQuery.isError && !status ? (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-border bg-subtle p-4">
          <p className="text-xs text-danger">{t('common.loadFailed')}</p>
          <Button type="button" variant="outline" onClick={() => void statusQuery.refetch()}>
            {t('common.refresh')}
          </Button>
        </div>
      ) : null}
      {!globallyEnabled && !statusQuery.isLoading && !statusQuery.isError && (
        <p className="text-xs text-muted">{t('settings.k113')}</p>
      )}

      <div className="space-y-2">
        <div className="flex flex-wrap items-center gap-2">
          <Switch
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
              <Label>{t('settings.k128')}</Label>
              <Input
                type="password"
                autoComplete="current-password"
                value={globalSwitchPassword}
                onChange={(e) => setGlobalSwitchPassword(e.target.value)}
              />
            </div>
            {!globalSwitchTarget && (
              <div className="space-y-1.5">
                <Label>{t('settings.k120')}</Label>
                <Input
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
                globalSwitchMutation.mutate({
                  enabled: globalSwitchTarget,
                  password: globalSwitchPassword,
                  verification_token: globalSwitchCode || undefined,
                })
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
                  <Label>{t('settings.k128')}</Label>
                  <Input
                    type="password"
                    autoComplete="current-password"
                    value={reenablePassword}
                    onChange={(e) => setReenablePassword(e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('settings.k120')}</Label>
                  <Input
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
                    reenableMutation.mutate({
                      password: reenablePassword,
                      verification_token: reenableCode,
                    })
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
                  <Label>{t('settings.k128')}</Label>
                  <Input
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
                  onClick={() => setupMutation.mutate({ password: setupPassword })}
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
            <Label>{t('settings.k119')}</Label>
            <div className="flex items-center gap-2">
              <Input className="font-mono" readOnly value={setupData.secret} />
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void copyManualSecret()}
              >
                <Copy className="h-4 w-4" />
              </Button>
            </div>
          </div>
          <div className="flex flex-wrap items-end gap-2">
            <div className="space-y-1.5">
              <Label>{t('settings.k120')}</Label>
              <Input
                inputMode="numeric"
                autoComplete="one-time-code"
                placeholder="123456"
                maxLength={6}
                value={confirmCode}
                onChange={(e) => setConfirmCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
              />
            </div>
            <div className="space-y-1.5">
              <Label>{t('settings.k128')}</Label>
              <Input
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
                confirmMutation.mutate({ code: confirmCode, password: confirmPassword })
              }
            >
              {t('settings.k121')}
            </Button>
          </div>
        </div>
      )}

      {recoveryCodes && (
        <div className="space-y-3 rounded-lg border border-warning/40 bg-warning/10 p-4">
          <p className="text-xs font-medium text-warning dark:text-warning-bright">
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
          {!setupData && !showDisable && !showRebind && !showViewQr && (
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
                  <Label>{t('settings.k128')}</Label>
                  <Input
                    type="password"
                    autoComplete="current-password"
                    value={setupPassword}
                    onChange={(e) => setSetupPassword(e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('settings.k120')}</Label>
                  <Input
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
                    setupMutation.mutate({
                      password: setupPassword,
                      verification_token: setupCode,
                    })
                  }
                >
                  <QrCode className="h-4 w-4" />
                  <span>{t('settings.k117')}</span>
                </Button>
                <Button type="button" variant="outline" onClick={() => setShowViewQr(false)}>
                  {t('settings.k133')}
                </Button>
              </div>
            </div>
          )}
          {showDisable && (
            <div className="space-y-3 rounded-lg border border-border p-4">
              <div className="space-y-1.5">
                <Label>{t('settings.k128')}</Label>
                <Input
                  type="password"
                  autoComplete="current-password"
                  value={disablePassword}
                  onChange={(e) => setDisablePassword(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('settings.k120')}</Label>
                <Input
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
                    disableMutation.mutate({
                      password: disablePassword,
                      verification_token: disableCode,
                    })
                  }
                >
                  {t('settings.k129')}
                </Button>
                <Button type="button" variant="outline" onClick={() => setShowDisable(false)}>
                  {t('settings.k133')}
                </Button>
              </div>
            </div>
          )}
          {showRebind && (
            <div className="space-y-3 rounded-lg border border-border p-4">
              <p className="text-xs font-medium text-warning dark:text-warning-bright">
                {t('settings.k140')}
              </p>
              <div className="space-y-1.5">
                <Label>{t('settings.k128')}</Label>
                <Input
                  type="password"
                  autoComplete="current-password"
                  value={rebindPassword}
                  onChange={(e) => setRebindPassword(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('settings.k120')}</Label>
                <Input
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
                    rebindMutation.mutate({
                      password: rebindPassword,
                      verification_token: rebindCode,
                    })
                  }
                >
                  {t('settings.k141')}
                </Button>
                <Button type="button" variant="outline" onClick={() => setShowRebind(false)}>
                  {t('settings.k133')}
                </Button>
              </div>
            </div>
          )}
        </div>
      )}

      {showUnbind && hasBinding && !setupData && !recoveryCodes && (
        <div className="space-y-3 rounded-lg border border-danger/40 bg-danger/10 p-4">
          <p className="text-xs font-medium text-danger dark:text-danger-bright">
            {t('settings.k172')}
          </p>
          <div className="flex flex-wrap items-end gap-2">
            <div className="space-y-1.5">
              <Label>{t('settings.k128')}</Label>
              <Input
                type="password"
                autoComplete="current-password"
                value={unbindPassword}
                onChange={(e) => setUnbindPassword(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label>{t('settings.k120')}</Label>
              <Input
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
                unbindMutation.mutate({
                  password: unbindPassword,
                  verification_token: unbindCode,
                })
              }
            >
              {t('settings.k173')}
            </Button>
            <Button type="button" variant="outline" onClick={() => setShowUnbind(false)}>
              {t('settings.k133')}
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
