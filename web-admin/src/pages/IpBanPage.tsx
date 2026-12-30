import { formatDateTime, parseStrictNonNegativeInt } from '@/lib/format';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Save } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { ApiRequestError, adminPathParams, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { Switch } from '@/components/ui/controls';
import { Input, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useToast } from '@/providers/toast';
import { QueryError } from '@/components/ui/query-state';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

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
  const dirtyKeysRef = useRef<Set<string>>(new Set());
  const formStateRef = useRef<Record<string, unknown>>({});
  formStateRef.current = formState;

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
    // C7-P2-2: refetch must not swallow unsaved edits.
    setFormState((prev) => {
      const next = { ...merged };
      for (const k of dirtyKeysRef.current) {
        if (k in prev) next[k] = prev[k];
      }
      return next;
    });
  }, [configQuery.data]);

  const setField = (key: string, value: unknown) => {
    dirtyKeysRef.current.add(key);
    setFormState((prev) => ({ ...prev, [key]: value }));
  };

  const saveMutation = useMutation({
    mutationFn: async () => {
      // Round-14 C14-P2-5: snapshot submitted values; onSuccess
      // clears only keys not edited again while saving.
      const snapshot = { ...formStateRef.current };
      // Round-6 V5 (C-M2): never save before config loaded.
      if (!configQuery.isSuccess) throw new ApiRequestError(t('common.loadFailed'));
      const payload: Record<string, unknown> = {};
      // C16-P2-6 (`round16_ipban_strict_parse`): security
      // thresholds never silently fall back/clamp/truncate.
      // Empty/invalid/out-of-range aborts and keeps the typed
      // value in place for correction.
      const num = (key: string, max: number) => {
        const raw = formState[key];
        const n = parseStrictNonNegativeInt(
          typeof raw === 'number' ? String(raw) : asStr(raw),
        );
        if (n === undefined || n === null || n < 1 || n > max) {
          throw new ApiRequestError(`${key}: ${t('settings.k002')}`);
        }
        return n;
      };
      // Round-25 (`round25_ipban_dirty_only`): only edited
      // keys are sent; untouched stored shapes ('yes'
      // enable, array whitelist, dirty thresholds) are
      // never rewritten by an adjacent edit.
      const dirty = dirtyKeysRef.current;
      if (dirty.has('ip_ban_enable')) {
        payload.ip_ban_enable = asBool(formState.ip_ban_enable, false);
      }
      if (dirty.has('ip_ban_probe_threshold')) {
        payload.ip_ban_probe_threshold = num('ip_ban_probe_threshold', 10000);
      }
      if (dirty.has('ip_ban_login_threshold')) {
        payload.ip_ban_login_threshold = num('ip_ban_login_threshold', 10000);
      }
      if (dirty.has('ip_ban_node_key_threshold')) {
        payload.ip_ban_node_key_threshold = num('ip_ban_node_key_threshold', 10000);
      }
      if (dirty.has('ip_ban_window_minutes')) {
        payload.ip_ban_window_minutes = num('ip_ban_window_minutes', 1440);
      }
      if (dirty.has('ip_ban_minutes')) {
        payload.ip_ban_minutes = num('ip_ban_minutes', 43200);
      }
      if (dirty.has('ip_ban_whitelist')) {
        payload.ip_ban_whitelist = asStr(formState.ip_ban_whitelist);
      }
      await unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/save', {
          params: { path: adminPathParams() },
          body: payload,
        }),
      );
      return snapshot;
    },
    onSuccess: (snapshot) => {
      for (const k of [...dirtyKeysRef.current]) {
        if (JSON.stringify(formStateRef.current[k]) === JSON.stringify(snapshot[k])) {
          dirtyKeysRef.current.delete(k);
        }
      }
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      toast.success(t('settings.k001'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('settings.k002'));
    },
  });

  // Round-26 C26-P2-1 form5: dirty stored shapes are
  // listed loudly (display shows defaults; untouched
  // values are never rewritten).
  const dirtyIpBanList = [
    'ip_ban_enable',
    'ip_ban_probe_threshold',
    'ip_ban_login_threshold',
    'ip_ban_node_key_threshold',
    'ip_ban_window_minutes',
    'ip_ban_minutes',
    'ip_ban_whitelist',
  ]
    .filter((k) => {
      const v = formState[k];
      if (v === null || v === undefined) return false;
      if (k === 'ip_ban_enable') return typeof v !== 'boolean';
      if (k === 'ip_ban_whitelist') return typeof v !== 'string';
      return !(
        (typeof v === 'number' && Number.isInteger(v)) ||
        (typeof v === 'string' && /^\d+$/.test(v.trim()))
      );
    })
    .map((k) => `${k}=${JSON.stringify(formState[k])}`);
  const whitelistCount = asStr(formState.ip_ban_whitelist)
    .split(/[\n,]/)
    .map((v) => v.trim())
    .filter(Boolean).length;
  const shieldStrip = [
    { label: t('settings.k189'), value: asStr(formState.ip_ban_probe_threshold, '30') },
    { label: t('settings.k191'), value: asStr(formState.ip_ban_login_threshold, '20') },
    { label: t('settings.k221'), value: asStr(formState.ip_ban_node_key_threshold, '30') },
    { label: t('settings.k193'), value: asStr(formState.ip_ban_window_minutes, '10') },
    { label: t('settings.k195'), value: asStr(formState.ip_ban_minutes, '60') },
    { label: t('settings.k197'), value: String(whitelistCount) },
  ];

  return (
    <div className="space-y-6">
      <PageHero title={t('shell.k030')} description={t('settings.k188')} />
      {dirtyIpBanList.length > 0 && (
        <p className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm text-amber-700 dark:text-amber-300">
          {t('settings.k236', { v0: dirtyIpBanList.join(', ') })}
        </p>
      )}

      {/* Shield status strip: live thresholds from the loaded form */}
      <section className="xb-hero-stat overflow-hidden rounded-[1.25rem]">
        <div className="grid grid-cols-2 gap-px bg-white/10 sm:grid-cols-3 xl:grid-cols-6">
          {shieldStrip.map((cell) => (
            <div key={cell.label} className="xb-hero-stat p-5 sm:p-6">
              <div className="font-display text-[2rem] leading-none font-[750] tabular-nums">
                {cell.value}
              </div>
              <div className="xb-hero-stat-label mt-2 text-sm font-semibold">{cell.label}</div>
            </div>
          ))}
        </div>
      </section>

      <div className="grid items-start gap-5 xl:grid-cols-[minmax(0,1fr)_440px]">
      <div className="space-y-6 rounded-[1.25rem] border border-border bg-surface p-6 sm:p-7">
        <div className="flex flex-wrap items-center justify-between gap-4 border-b border-border pb-5">
          <h3 className="text-xl font-bold tracking-[-0.01em]">{t('settings.k187')}</h3>
        <Switch
          checked={asBool(formState.ip_ban_enable, false)}
          onCheckedChange={(v) => setField('ip_ban_enable', v)}
        />
        </div>
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label>{t('settings.k189')}</Label>
            <Input
              type="number"
              min={1}
              className="font-display text-xl font-[750] tabular-nums"
              value={asStr(formState.ip_ban_probe_threshold, '30')}
              onChange={(e) => setField('ip_ban_probe_threshold', e.target.value)}
            />
            <p className="text-sm leading-relaxed text-secondary">{t('settings.k190')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k191')}</Label>
            <Input
              type="number"
              min={1}
              className="font-display text-xl font-[750] tabular-nums"
              value={asStr(formState.ip_ban_login_threshold, '20')}
              onChange={(e) => setField('ip_ban_login_threshold', e.target.value)}
            />
            <p className="text-sm leading-relaxed text-secondary">{t('settings.k192')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k221')}</Label>
            <Input
              type="number"
              min={1}
              className="font-display text-xl font-[750] tabular-nums"
              value={asStr(formState.ip_ban_node_key_threshold, '30')}
              onChange={(e) => setField('ip_ban_node_key_threshold', e.target.value)}
            />
            <p className="text-sm leading-relaxed text-secondary">{t('settings.k222')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k193')}</Label>
            <Input
              type="number"
              min={1}
              className="font-display text-xl font-[750] tabular-nums"
              value={asStr(formState.ip_ban_window_minutes, '10')}
              onChange={(e) => setField('ip_ban_window_minutes', e.target.value)}
            />
            <p className="text-sm leading-relaxed text-secondary">{t('settings.k194')}</p>
          </div>
          <div className="space-y-1.5">
            <Label>{t('settings.k195')}</Label>
            <Input
              type="number"
              min={1}
              className="font-display text-xl font-[750] tabular-nums"
              value={asStr(formState.ip_ban_minutes, '60')}
              onChange={(e) => setField('ip_ban_minutes', e.target.value)}
            />
            <p className="text-sm leading-relaxed text-secondary">{t('settings.k196')}</p>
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
          <p className="text-sm leading-relaxed text-secondary">{t('settings.k198')}</p>
        </div>

        <div className="flex justify-end border-t border-border pt-5">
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
  return formatDateTime(epoch);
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
    // C15-P2-9 (`round15_snapshot_clear`): vars snapshot.
    mutationFn: async (vars: { mins: number; ip: string; note: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/ip-ban/ban', {
          params: { path: adminPathParams() },
          body: { ip: vars.ip.trim(), note: vars.note.trim(), minutes: vars.mins },
        }),
      ),
    onSuccess: (_data, vars) => {
      invalidate();
      setIp((prev) => (prev === vars.ip ? '' : prev));
      setNote((prev) => (prev === vars.note ? '' : prev));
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

  // Round-14: ban/unban migrated to the generic mutex.
  const banMutex = useActionMutex();
  const banPending = useMutexPendingList(banMutex, 'ip-ban', [
    banMutation.isPending,
    unbanMutation.isPending,
  ]);

  const list = listQuery.data?.list ?? [];

  return (
    <div className="space-y-5 rounded-[1.25rem] border border-border bg-surface p-6 xl:sticky xl:top-24">
      <div className="flex items-center justify-between">
        <div className="space-y-1">
          <h3 className="text-xl font-bold tracking-[-0.01em]">{t('settings.k200')}</h3>
          <p className="text-sm leading-relaxed text-secondary">{t('settings.k201')}</p>
        </div>
        <Button type="button" variant="outline" onClick={() => void listQuery.refetch()}>
          {t('settings.k220')}
        </Button>
      </div>

      <div className="grid grid-cols-1 gap-3 rounded-xl bg-subtle/50 p-4">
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
          className="w-full"
          disabled={banPending || !ip.trim()}
          onClick={() => {
            if (banPending) return;
            // Round-12 C12-P2-3: empty/0/negative/fractional
            // minutes error out instead of silently banning 60.
            const mins = parseStrictNonNegativeInt(minutes);
            if (mins === undefined || mins === null || mins < 1) {
              toast.error(t('settings.k235'));
              return;
            }
            banMutation.mutate({ mins, ip, note });
          }}
        >
          {t('settings.k207')}
        </Button>
      </div>

      <div className="xb-section-rule">
        <span className="font-display text-2xl font-[750] tabular-nums">{list.length}</span>
        <span className="text-sm font-semibold text-secondary">{t('settings.k200')}</span>
      </div>
      {listQuery.isError ? (
        <QueryError onRetry={() => void listQuery.refetch()} />
      ) : list.length === 0 ? (
        <p className="rounded-xl bg-subtle/50 p-5 text-[0.9375rem] text-secondary">{t('settings.k209')}</p>
      ) : (
        <div className="space-y-3">
          {list.map((e) => (
            <div key={`${e.ip}-${e.reason}`} className="space-y-2 rounded-xl border border-border border-l-4 border-l-danger/70 p-4">
              <div className="min-w-40">
                <div className="font-mono text-lg font-bold">{e.ip}</div>
                <div className="text-sm text-secondary">{reasonText(e)}</div>
              </div>
              <div className="text-sm text-secondary">
                {t('settings.k211')}: {fmtTime(e.banned_at)}
              </div>
              <div className="text-sm text-secondary">
                {t('settings.k212')}: {fmtTime(e.expires_at)}
              </div>
              <div className="pt-1">
                <Button
                  type="button"
                  variant="outline"
                  disabled={banPending}
                  onClick={() => { if (!banPending) unbanMutation.mutate(e.ip); }}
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
