import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Save } from 'lucide-react';
import { useEffect, useState } from 'react';
import { ApiRequestError, adminPathParams, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/controls';
import { Input, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

type ConfigRecord = Record<string, unknown>;

function readSection(root: unknown, key: string): ConfigRecord {
  if (typeof root !== 'object' || root === null) return {};
  const sec = (root as ConfigRecord)[key];
  return typeof sec === 'object' && sec !== null && !Array.isArray(sec)
    ? (sec as ConfigRecord)
    : {};
}

function asStr(val: unknown, fallback = ''): string {
  if (typeof val === 'string') return val;
  if (typeof val === 'number') return String(val);
  return fallback;
}

function asBool(val: unknown, fallback = false): boolean {
  if (typeof val === 'boolean') return val;
  if (val === 1 || val === '1' || val === 'true') return true;
  if (val === 0 || val === '0' || val === 'false') return false;
  return fallback;
}

// IP brute-force ban settings (ip_ban_*), moved out of the system
// settings security tab into its own 安全与风控 entry. Same config
// fetch/save endpoints and keys as before — only the UI home changed.
export function IpBanPage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [formState, setFormState] = useState<Record<string, unknown>>({});

  const configQuery = useQuery({
    queryKey: ['admin', 'config'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/config/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  useEffect(() => {
    if (!configQuery.data) return;
    const merged: Record<string, unknown> = {};
    for (const secKey of [
      'site',
      'safe',
      'email',
      'subscribe',
      'subscribe_template',
      'server',
      'invite',
      'telegram',
      'frontend',
    ]) {
      Object.assign(merged, readSection(configQuery.data, secKey));
    }
    setFormState(merged);
  }, [configQuery.data]);

  const setField = (key: string, value: unknown) => {
    setFormState((prev) => ({ ...prev, [key]: value }));
  };

  const saveMutation = useMutation({
    mutationFn: async () => {
      const payload: Record<string, unknown> = {};
      // Numeric fields: empty/invalid input falls back to the
      // default instead of persisting 0 (which would clamp to a
      // ban-on-first-probe threshold of 1 server-side).
      const num = (key: string, fallback: number, max: number) => {
        const n = Number(formState[key]);
        return Number.isFinite(n) && n >= 1 ? Math.min(Math.trunc(n), max) : fallback;
      };
      payload.ip_ban_enable = asBool(formState.ip_ban_enable, false);
      payload.ip_ban_probe_threshold = num('ip_ban_probe_threshold', 30, 10000);
      payload.ip_ban_login_threshold = num('ip_ban_login_threshold', 20, 10000);
      payload.ip_ban_node_key_threshold = num('ip_ban_node_key_threshold', 30, 10000);
      payload.ip_ban_window_minutes = num('ip_ban_window_minutes', 10, 1440);
      payload.ip_ban_minutes = num('ip_ban_minutes', 60, 43200);
      payload.ip_ban_whitelist = asStr(formState.ip_ban_whitelist);
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/save', {
          params: { path: adminPathParams() },
          body: payload,
        }),
      );
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      toast.success(t('settings.k001'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('settings.k002'));
    },
  });

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('shell.k030')}</h1>
        <p className="text-xs text-secondary">{t('settings.k188')}</p>
      </div>

      <div className="rounded-xl border border-border bg-surface p-6 space-y-5">
        <div className="space-y-1">
          <h3 className="text-sm font-semibold">{t('settings.k187')}</h3>
        </div>
        <Switch
          checked={asBool(formState.ip_ban_enable, false)}
          onCheckedChange={(v) => setField('ip_ban_enable', v)}
        />
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label>{t('settings.k189')}</Label>
            <Input
              type="number"
              min={1}
              value={asStr(formState.ip_ban_probe_threshold, '30')}
              onChange={(e) => setField('ip_ban_probe_threshold', Number(e.target.value))}
            />
            <p className="text-xs text-muted">{t('settings.k190')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k191')}</Label>
            <Input
              type="number"
              min={1}
              value={asStr(formState.ip_ban_login_threshold, '20')}
              onChange={(e) => setField('ip_ban_login_threshold', Number(e.target.value))}
            />
            <p className="text-xs text-muted">{t('settings.k192')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k221')}</Label>
            <Input
              type="number"
              min={1}
              value={asStr(formState.ip_ban_node_key_threshold, '30')}
              onChange={(e) => setField('ip_ban_node_key_threshold', Number(e.target.value))}
            />
            <p className="text-xs text-muted">{t('settings.k222')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k193')}</Label>
            <Input
              type="number"
              min={1}
              value={asStr(formState.ip_ban_window_minutes, '10')}
              onChange={(e) => setField('ip_ban_window_minutes', Number(e.target.value))}
            />
            <p className="text-xs text-muted">{t('settings.k194')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k195')}</Label>
            <Input
              type="number"
              min={1}
              value={asStr(formState.ip_ban_minutes, '60')}
              onChange={(e) => setField('ip_ban_minutes', Number(e.target.value))}
            />
            <p className="text-xs text-muted">{t('settings.k196')}</p>
          </div>
        </div>
        <div className="space-y-1.5">
          <Label>{t('settings.k197')}</Label>
          <Textarea
            rows={3}
            placeholder={'203.0.113.7\n198.51.100.0/24'}
            value={asStr(formState.ip_ban_whitelist)}
            onChange={(e) => setField('ip_ban_whitelist', e.target.value)}
          />
          <p className="text-xs text-muted">{t('settings.k198')}</p>
        </div>

        <div className="flex justify-end">
          <Button
            type="button"
            disabled={saveMutation.isPending || configQuery.isLoading}
            onClick={() => saveMutation.mutate()}
          >
            <Save className="h-4 w-4" />
            <span>{t('settings.k046')}</span>
          </Button>
        </div>
      </div>

      <BanLogSection />
    </div>
  );
}

interface BanEntry {
  ip: string;
  reason: string;
  count: number;
  window_minutes: number;
  note: string;
  banned_at: number;
  expires_at: number;
}

function fmtTime(epoch: number): string {
  if (!epoch) return '-';
  return new Date(epoch * 1000).toLocaleString();
}

function reasonText(e: BanEntry): string {
  if (e.reason === 'manual') return e.note || t('settings.k215');
  const label =
    e.reason === 'login'
      ? t('settings.k214')
      : e.reason === 'node_key'
        ? t('settings.k223')
        : t('settings.k213');
  if (e.count > 0 && e.window_minutes > 0) {
    return `${e.window_minutes} ${t('settings.k216')} ${label} ${e.count} ${t('settings.k217')}`;
  }
  return label;
}

// Blacklist log: currently banned IPs + manual ban / unban.
function BanLogSection() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const [ip, setIp] = useState('');
  const [note, setNote] = useState('');
  const [minutes, setMinutes] = useState('60');

  const listQuery = useQuery({
    queryKey: ['admin', 'ip-ban-list'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/ip-ban/list', {
          params: { path: adminPathParams() },
        }),
      ) as { list: BanEntry[] },
  });

  const invalidate = () =>
    void queryClient.invalidateQueries({ queryKey: ['admin', 'ip-ban-list'] });

  const banMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/ip-ban/ban', {
          params: { path: adminPathParams() },
          body: { ip: ip.trim(), note: note.trim(), minutes: Number(minutes) || 60 },
        }),
      ),
    onSuccess: () => {
      invalidate();
      setIp('');
      setNote('');
      toast.success(t('settings.k218'));
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('settings.k002')),
  });

  const unbanMutation = useMutation({
    mutationFn: async (target: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/ip-ban/unban', {
          params: { path: adminPathParams() },
          body: { ip: target },
        }),
      ),
    onSuccess: () => {
      invalidate();
      toast.success(t('settings.k219'));
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('settings.k002')),
  });

  const list = listQuery.data?.list ?? [];

  return (
    <div className="rounded-xl border border-border bg-surface p-6 space-y-5">
      <div className="flex items-center justify-between">
        <div className="space-y-1">
          <h3 className="text-sm font-semibold">{t('settings.k200')}</h3>
          <p className="text-xs text-muted">{t('settings.k201')}</p>
        </div>
        <Button type="button" variant="outline" onClick={() => void listQuery.refetch()}>
          {t('settings.k220')}
        </Button>
      </div>

      <div className="grid grid-cols-1 gap-3 sm:grid-cols-[2fr_2fr_1fr_auto] sm:items-end">
        <div className="space-y-1.5">
          <Label>{t('settings.k203')}</Label>
          <Input
            placeholder={t('settings.k204')}
            value={ip}
            onChange={(e) => setIp(e.target.value)}
          />
        </div>
        <div className="space-y-1.5">
          <Label>{t('settings.k205')}</Label>
          <Input
            placeholder={t('settings.k215')}
            value={note}
            onChange={(e) => setNote(e.target.value)}
          />
        </div>
        <div className="space-y-1.5">
          <Label>{t('settings.k206')}</Label>
          <Input
            type="number"
            min={1}
            value={minutes}
            onChange={(e) => setMinutes(e.target.value)}
          />
        </div>
        <Button
          type="button"
          disabled={banMutation.isPending || !ip.trim()}
          onClick={() => banMutation.mutate()}
        >
          {t('settings.k207')}
        </Button>
      </div>

      {list.length === 0 ? (
        <p className="text-sm text-muted">{t('settings.k209')}</p>
      ) : (
        <div className="divide-y divide-border">
          {list.map((e) => (
            <div key={e.ip} className="flex flex-wrap items-center gap-x-4 gap-y-1 py-3">
              <div className="min-w-40">
                <div className="text-sm font-semibold">{e.ip}</div>
                <div className="text-xs text-muted">{reasonText(e)}</div>
              </div>
              <div className="text-xs text-muted">
                {t('settings.k211')}: {fmtTime(e.banned_at)}
              </div>
              <div className="text-xs text-muted">
                {t('settings.k212')}: {fmtTime(e.expires_at)}
              </div>
              <div className="ml-auto">
                <Button
                  type="button"
                  variant="outline"
                  disabled={unbanMutation.isPending}
                  onClick={() => unbanMutation.mutate(e.ip)}
                >
                  {t('settings.k208')}
                </Button>
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
