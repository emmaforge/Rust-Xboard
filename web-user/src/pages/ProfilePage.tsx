import { useCommConfig, useSubscription, useUserInfo } from '@/api/queries';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Copy, ExternalLink, KeyRound, RefreshCw, Send, Trash2 } from 'lucide-react';
import { type FormEvent, useEffect, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope, unwrapSuccess } from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/controls';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { copyTextToClipboard } from '@/lib/clipboard';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';
import { QueryError } from '@/components/ui/query-state';
import { isSafeHttpsUrl } from '@/lib/safeUrl';

export function ProfilePage() {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [oldPassword, setOldPassword] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [confirmPassword, setConfirmPassword] = useState('');
  const [resetConfirmOpen, setResetConfirmOpen] = useState(false);
  const [bindRevealed, setBindRevealed] = useState(false);
  useEffect(() => {
    if (!bindRevealed) return;
    const timer = window.setTimeout(() => setBindRevealed(false), 180_000);
    return () => window.clearTimeout(timer);
  }, [bindRevealed]);

  const userQuery = useUserInfo();

  const subQuery = useSubscription();

  const commConfigQuery = useCommConfig();

  const botQuery = useQuery({
    queryKey: ['user', 'telegram-bot'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/telegram/getBotInfo')),
    enabled: commConfigQuery.data?.is_telegram === 1,
    retry: false,
  });

  const sessionsQuery = useQuery({
    queryKey: ['user', 'sessions'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/getActiveSession')),
  });

  const saveError = (error: unknown) =>
    toast.error(error instanceof ApiRequestError ? t(error.message) : t('Save failed'));

  const prefMutation = useMutation({
    mutationFn: async (payload: { remind_expire?: boolean; remind_traffic?: boolean }) =>
      unwrapSuccess(
        await apiClient.POST('/api/v1/user/update', {
          body: payload,
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
      toast.success(t('profile.prefSaved'));
    },
    onError: saveError,
  });

  const passwordMutation = useMutation({
    mutationFn: async (vars: { oldPassword: string; newPassword: string; confirmPassword: string }) =>
      unwrapSuccess(
        await apiClient.POST('/api/v1/user/changePassword', {
          body: {
            old_password: vars.oldPassword,
            new_password: vars.newPassword,
          },
        }),
      ),
    onSuccess: (_data, vars) => {
      setOldPassword((cur) => (cur === vars.oldPassword ? '' : cur));
      setNewPassword((cur) => (cur === vars.newPassword ? '' : cur));
      setConfirmPassword((cur) => (cur === vars.confirmPassword ? '' : cur));
      void queryClient.invalidateQueries({ queryKey: ['user', 'sessions'] });
      toast.success(t('profile.passwordSaved'));
    },
    onError: saveError,
  });

  const resetSecurityMutation = useMutation({
    mutationFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/resetSecurity')),
    // Refresh even after an uncertain reply. The server may have committed the change.
    onSettled: () => {
      setBindRevealed(false);
      void queryClient.invalidateQueries({ queryKey: ['user', 'subscribe'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'info'] });
    },
    onSuccess: async (newSubUrl) => {
      setResetConfirmOpen(false);
      if (!newSubUrl.trim()) {
        toast.success(t('profile.resetSubSuccess'));
        toast.toast(t('dash.subUrlNotConfigured'));
        return;
      }
      // Best effort: the reset already succeeded; a failed copy must not
      // surface as a reset error (non-secure HTTP contexts fall back
      // to the legacy textarea path inside the helper).
      const copied = await copyTextToClipboard(newSubUrl);
      toast.success(t('profile.resetSubSuccess'));
      if (!copied) toast.error(t('Request failed, please try again later'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Reset failed'),
      );
    },
  });

  const revokeSessionMutation = useMutation({
    mutationFn: async (sessionId: string) =>
      unwrapSuccess(
        await apiClient.POST('/api/v1/user/removeActiveSession', {
          body: { session_id: sessionId },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['user', 'sessions'] });
      toast.success(t('profile.sessionRevoked'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const handlePasswordSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (passwordMutation.isPending) return;
    if (newPassword !== confirmPassword) {
      toast.error(t('auth.passwordMismatch'));
      return;
    }
    if (newPassword === oldPassword) {
      toast.error(t('auth.passwordMismatch'));
      return;
    }
    passwordMutation.mutate({ oldPassword, newPassword, confirmPassword });
  };

  const handleCopyBindCommand = async (cmd: string) => {
    if (await copyTextToClipboard(cmd)) {
      toast.success(t('common.copied'));
    } else {
      toast.error(t('Request failed, please try again later'));
    }
  };

  const user = userQuery.data;
  const sub = subQuery.data;
  const bindCommand = sub?.subscribe_url ? `/bind ${sub.subscribe_url}` : '';
  const botUsername = botQuery.data?.username;
  const discussLink = commConfigQuery.data?.telegram_discuss_link;
  const sessions = sessionsQuery.data ?? [];

  return (
    <div className="space-y-6">
      <div>
        <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('profile.title')}</h1>
        {user?.email && <p className="mt-1 text-sm text-secondary">{user.email}</p>}
      </div>
      {((userQuery.isError && !user) || (subQuery.isError && !sub)) && (
        <QueryError
          onRetry={() => {
            void userQuery.refetch();
            void subQuery.refetch();
          }}
        />
      )}

      <div className="grid grid-cols-1 gap-6 lg:grid-cols-2">
        {/* Change Password */}
        <section className="xb-surface rounded-2xl p-6">
          <div className="mb-4 flex items-center gap-2">
            <KeyRound className="h-4 w-4 text-brand" />
            <h2 className="text-base font-bold text-foreground">
              {t('profile.changePassword')}
            </h2>
          </div>

          <form onSubmit={handlePasswordSubmit} className="space-y-4">
            <fieldset disabled={passwordMutation.isPending} className="space-y-4 min-w-0">
              {([
                ['old', 'profile.oldPassword', oldPassword, setOldPassword],
                ['new', 'profile.newPassword', newPassword, setNewPassword],
                ['confirm', 'auth.confirmPassword', confirmPassword, setConfirmPassword],
              ] as const).map(([field, label, value, update]) => (
                <div key={field} className="space-y-1.5">
                  <Label htmlFor={`prof-${field}-pw`}>{t(label)}</Label>
                  <Input
                    id={`prof-${field}-pw`}
                    type="password"
                    autoComplete={field === 'old' ? 'current-password' : 'new-password'}
                    minLength={field === 'old' ? undefined : 8}
                    required
                    value={value}
                    onChange={e => update(e.target.value)}
                  />
                </div>
              ))}
              <Button type="submit" disabled={passwordMutation.isPending}>
                {t('common.save')}
              </Button>
            </fieldset>
          </form>
        </section>

        {/* Subscription Credential Rotation & Email Reminders */}
        <div className="space-y-6">
          <section className="xb-surface rounded-2xl p-6 space-y-4">
            <h2 className="text-base font-bold text-foreground">
              {t('profile.resetSubTitle')}
            </h2>
            <p className="text-xs text-secondary leading-relaxed">{t('profile.resetSubDesc')}</p>
            {user?.uuid && (
              <div
                dir="ltr"
                className="rounded-xl bg-subtle px-3.5 py-2.5 text-left font-mono text-xs text-secondary break-all"
              >
                UUID: {user.uuid}
              </div>
            )}
            <Button
              type="button"
              variant="outline"
              onClick={() => setResetConfirmOpen(true)}
            >
              <RefreshCw className="h-4 w-4" />
              <span>{t('profile.resetSubBtn')}</span>
            </Button>
          </section>

          <section className="xb-surface rounded-2xl p-6 space-y-4">
            <h2 className="text-base font-bold text-foreground">
              {t('profile.notifications')}
            </h2>

            {([
              ['remind_expire', 'profile.remindExpire'],
              ['remind_traffic', 'profile.remindTraffic'],
            ] as const).map(([field, label]) => (
              <div key={field} className="flex items-center justify-between gap-4 [&+div]:border-t [&+div]:border-border [&+div]:pt-4">
                <span className="text-sm text-foreground">{t(label)}</span>
                <Switch
                  aria-label={t(label)}
                  checked={Boolean(user?.[field])}
                  disabled={!user || prefMutation.isPending}
                  onCheckedChange={checked => prefMutation.mutate({ [field]: checked })}
                />
              </div>
            ))}
          </section>
        </div>
      </div>

      {/* Telegram Bot Binding */}
      <section className="xb-surface rounded-2xl p-6 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <Send className="h-4 w-4 text-brand" />
            <h2 className="text-base font-bold text-foreground">
              {t('profile.telegramTitle')}
            </h2>
          </div>

          <span className="rounded-lg bg-subtle px-2.5 py-1 text-xs font-medium text-secondary tabular-nums">
            {user?.telegram_id
              ? t('profile.telegramBound', { id: user.telegram_id })
              : t('profile.telegramUnbound')}
          </span>
        </div>

        {bindCommand && (
          <div className="space-y-3 text-sm">
            <p className="text-xs text-secondary">{t('profile.telegramStep1')}</p>
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
              <code
                dir="ltr"
                className="flex-1 break-all rounded-xl border border-border bg-subtle px-3.5 py-2.5 text-left text-xs text-foreground"
              >
                {bindRevealed ? bindCommand : '/bind ••••••••••••'}
              </code>
              <Button type="button" variant="ghost" size="sm" onClick={() => setBindRevealed((v) => !v)}>
                <span>{bindRevealed ? t('profile.hideCommand') : t('profile.showCommand')}</span>
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void handleCopyBindCommand(bindCommand)}
              >
                <Copy className="h-3.5 w-3.5" />
                <span>{t('dash.copySubLink')}</span>
              </Button>
            </div>
          </div>
        )}

        {bindCommand && botUsername && <p className="text-xs text-secondary">{t('profile.telegramStep2')}</p>}
        <div className="flex flex-wrap items-center gap-3 pt-1">
          {botUsername && (
            <Button asChild size="sm">
              <a
                href={`https://t.me/${encodeURIComponent(botUsername)}`}
                target="_blank"
                rel="noreferrer"
              >
                <span>{t('profile.openTelegramBot')}</span>
                <ExternalLink className="h-3.5 w-3.5" />
              </a>
            </Button>
          )}
          {discussLink && isSafeHttpsUrl(discussLink) && (
            <Button asChild variant="outline" size="sm">
              <a href={discussLink} target="_blank" rel="noreferrer">
                <span>{t('profile.joinDiscuss')}</span>
                <ExternalLink className="h-3.5 w-3.5" />
              </a>
            </Button>
          )}
        </div>
      </section>

      {/* Active Sessions */}
      <section className="xb-surface rounded-2xl p-6">
        <h2 className="mb-4 text-base font-bold text-foreground">
          {t('profile.sessionsTitle')}
        </h2>

        {sessionsQuery.isError && !sessionsQuery.data ? (
          <QueryError onRetry={() => void sessionsQuery.refetch()} />
        ) : sessionsQuery.isLoading ? (
          <p className="py-4 text-sm text-secondary">{t('common.loading')}</p>
        ) : sessions.length === 0 ? (
          <p className="py-4 text-sm text-secondary">{t('common.empty')}</p>
        ) : (
          <div className="divide-y divide-border">
            {sessions.map((session) => (
              <div
                key={session.id}
                className="flex flex-wrap items-center justify-between gap-3 py-3 text-sm"
              >
                <div>
                  <p className="font-medium text-foreground">{session.device}</p>
                  <p className="mt-0.5 text-xs text-secondary tabular-nums">
                    {session.ip} · {formatDateTime(session.last_used_at ?? session.created_at)}
                  </p>
                  <p className="mt-0.5 text-xs text-secondary/70 tabular-nums">
                    {t('profile.sessionName').replace(':name', session.name || `#${session.id}`)}
                  </p>
                </div>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  disabled={revokeSessionMutation.isPending}
                  onClick={() => {
                    if (window.confirm(t('profile.revokeSession'))) {
                      revokeSessionMutation.mutate(String(session.id));
                    }
                  }}
                >
                  <Trash2 className="h-3.5 w-3.5 text-danger" />
                  <span className="text-danger">{t('profile.revokeSession')}</span>
                </Button>
              </div>
            ))}
          </div>
        )}
      </section>

      {/* Confirm Reset Subscription Dialog */}
      <Dialog open={resetConfirmOpen} onOpenChange={open => { if (!resetSecurityMutation.isPending) setResetConfirmOpen(open); }}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('profile.resetConfirmTitle')}</DialogTitle>
            <DialogDescription>{t('profile.resetSubDesc')}</DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2 pt-2">
            <Button
              type="button"
              variant="outline"
              disabled={resetSecurityMutation.isPending}
              onClick={() => setResetConfirmOpen(false)}
            >
              {t('common.cancel')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={resetSecurityMutation.isPending}
              onClick={() => resetSecurityMutation.mutate()}
            >
              {t('common.confirm')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </div>
  );
}
