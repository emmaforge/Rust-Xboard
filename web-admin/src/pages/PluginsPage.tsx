import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Puzzle, Settings2 } from 'lucide-react';
import { type FormEvent, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { Switch } from '@/components/ui/controls';
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Select } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

type PluginInfo = Schemas['PluginInfoDto'];

function configValueToString(value: unknown): string {
  if (typeof value === 'string') return value;
  if (typeof value === 'boolean') return value ? 'true' : 'false';
  if (typeof value === 'number') return String(value);
  if (value === null || value === undefined) return '';
  return JSON.stringify(value);
}

/** Coerce an edited text value back to the original JSON type so the
 * backend schema validation (string/boolean/number) still passes. */
function coerceEditedValue(original: unknown, raw: string): unknown {
  if (typeof original === 'number') {
    const parsed = Number(raw);
    return raw.trim() === '' || Number.isNaN(parsed) ? raw : parsed;
  }
  if (typeof original === 'boolean') {
    return raw === 'true' ? true : raw === 'false' ? false : raw;
  }
  return raw;
}

export function PluginsPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [typeFilter, setTypeFilter] = useState('');
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<PluginInfo | null>(null);
  const [configValues, setConfigValues] = useState<Record<string, unknown>>({});
  const [rawConfig, setRawConfig] = useState<unknown>(undefined);
  const [configLoaded, setConfigLoaded] = useState(false);
  const configSeqRef = useRef(0);

  const typesQuery = useQuery({
    queryKey: ['admin', 'plugin-types'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plugin/types', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const pluginsQuery = useQuery({
    queryKey: ['admin', 'plugins', typeFilter],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plugin/getPlugins', {
          params: {
            path: adminPathParams(),
            query: typeFilter ? { type: typeFilter } : {},
          },
        }),
      ),
  });

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'plugins'] });
  };

  const toggleMutation = useMutation({
    mutationFn: async (plugin: PluginInfo) =>
      unwrapEnvelope(
        await apiClient.POST(
          plugin.is_enabled
            ? '/api/v2/{secure_path}/plugin/disable'
            : '/api/v2/{secure_path}/plugin/enable',
          {
            params: { path: adminPathParams() },
            body: { code: plugin.code },
          },
        ),
      ),
    onSuccess: (_data, plugin) => {
      invalidate();
      toast.success(plugin.is_enabled ? t('plugins.k019', { v0: plugin.name }) : t('plugins.k020', { v0: plugin.name }));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('orders.k011'));
    },
  });

  const installMutation = useMutation({
    mutationFn: async (plugin: PluginInfo) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plugin/install', {
          params: { path: adminPathParams() },
          body: { code: plugin.code },
        }),
      ),
    onSuccess: (_data, plugin) => {
      invalidate();
      toast.success(t('plugins.k021', { v0: plugin.name }));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('plugins.k001'));
    },
  });

  const uninstallMutation = useMutation({
    mutationFn: async (plugin: PluginInfo) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plugin/uninstall', {
          params: { path: adminPathParams() },
          body: { code: plugin.code },
        }),
      ),
    onSuccess: (deleted, plugin) => {
      invalidate();
      // `delete_plugin` returns false when the row vanished between the
      // can-uninstall check and the delete (another admin, or a retry
      // after a first delete) — do not toast success for a no-op.
      if (deleted === false) {
        toast.error(t('plugins.k035', { v0: plugin.name }));
        return;
      }
      toast.success(t('plugins.k022', { v0: plugin.name }));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('plugins.k002'));
    },
  });

  const upgradeMutation = useMutation({
    mutationFn: async (plugin: PluginInfo) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plugin/upgrade', {
          params: { path: adminPathParams() },
          body: { code: plugin.code },
        }),
      ),
    onSuccess: (data, plugin) => {
      invalidate();
      const upgraded =
        typeof data === 'object' && data !== null && 'upgraded' in data
          ? Boolean((data as Record<string, unknown>).upgraded)
          : false;
      toast.success(upgraded ? t('plugins.k023', { v0: plugin.name }) : t('plugins.k024', { v0: plugin.name }));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('plugins.k003'));
    },
  });

  const saveConfigMutation = useMutation({
    mutationFn: async () => {
      if (!configLoaded || !editing) throw new ApiRequestError(t('common.loadFailed'));
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plugin/config', {
          params: { path: adminPathParams() },
          body: {
            code: editing.code,
            config: rawConfig !== undefined ? rawConfig : configValues,
          },
        }),
      );
    },
    onSuccess: () => {
      setDrawerOpen(false);
      invalidate();
      toast.success(t('plugins.k004'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    },
  });

  // Round-11 C11-P2-4: plugin lifecycle actions are mutually
  // exclusive page-wide (enable-in-flight must not race uninstall).
  // Round-12 C12-P2-2: saveConfig joins the set -- config save
  // must not race lifecycle actions in either direction.
  const pluginActionPending =
    toggleMutation.isPending ||
    installMutation.isPending ||
    uninstallMutation.isPending ||
    upgradeMutation.isPending ||
    saveConfigMutation.isPending;

  const openConfig = async (plugin: PluginInfo) => {
    if (pluginActionPending) return;
    // C7-P1-6: sequence guard -- a slow A response must not
    // overwrite B's config after B was opened.
    const seq = ++configSeqRef.current;
    setEditing(plugin);
    setRawConfig(undefined);
    setConfigValues({});
    setConfigLoaded(false);
    setDrawerOpen(true);
    try {
      const cfg = await unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plugin/config', {
          params: { path: adminPathParams(), query: { code: plugin.code } },
        }),
      );
      if (seq !== configSeqRef.current) return;
      // Round-25 (`round25_plugin_config_preserve`): a
      // non-object stored config carries verbatim on save
      // instead of being cleared to {}.
      setRawConfig(
        typeof cfg === 'object' && cfg !== null && !Array.isArray(cfg)
          ? undefined
          : cfg,
      );
      setConfigValues(
        typeof cfg === 'object' && cfg !== null && !Array.isArray(cfg)
          ? (cfg as Record<string, unknown>)
          : {},
      );
      if (seq === configSeqRef.current) setConfigLoaded(true);
    } catch {
      if (seq !== configSeqRef.current) return;
      // Round-9 §④: list snapshot is display-only; save stays
      // disabled (configLoaded=false) so a stale snapshot cannot
      // overwrite the stored config.
      const listed =
        typeof plugin.config === 'object' && plugin.config !== null && !Array.isArray(plugin.config)
          ? (plugin.config as Record<string, unknown>)
          : {};
      setConfigValues(listed);
    }
  };

  const handleConfigSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!pluginActionPending) saveConfigMutation.mutate();
  };

  const plugins = pluginsQuery.data ?? [];
  const installedCount = plugins.filter((pl) => pl.is_installed).length;
  const enabledCount = plugins.filter((pl) => pl.is_enabled).length;

  return (
    <div className="space-y-6">
      
      <PageHero
        title={t('plugins.k005')}
        description={t('plugins.k034')}
        statValue={enabledCount}
        statLabel={t('common.enable')}
        actions={<>
<div className="flex items-center gap-2">
          <Label>{t('plugins.k006')}</Label>
          <Select value={typeFilter} onChange={(e) => setTypeFilter(e.target.value)}>
            <option value="">{t('common.all')}</option>
            {(typesQuery.data ?? []).map((t) => (
              <option key={t.value} value={t.value}>
                {t.label}
              </option>
            ))}
          </Select>
        </div>
</>}
      />

      {/* Gallery wall: one tall tile per plugin, ledger meta, footer switch */}
      {pluginsQuery.isLoading ? (
        <p className="rounded-[1.25rem] border border-border bg-surface p-10 text-center text-[0.9375rem] text-secondary">
          {t('plugins.k033')}
        </p>
      ) : plugins.length === 0 ? (
        <p className="rounded-[1.25rem] border border-border bg-surface p-10 text-center text-[0.9375rem] text-secondary">
          {t('plugins.k032')}
        </p>
      ) : (
        <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">
          {plugins.map((plugin) => (
            <article
              key={plugin.code}
              className={`flex min-h-64 flex-col rounded-[1.25rem] border bg-surface p-5 ${
                plugin.is_enabled ? 'border-brand/60' : 'border-border'
              }`}
            >
              <div className="flex items-start justify-between gap-3">
                <span
                  className={`flex h-12 w-12 shrink-0 items-center justify-center rounded-2xl ${
                    plugin.is_enabled ? 'bg-brand text-brand-fg' : 'bg-subtle text-secondary'
                  }`}
                >
                  <Puzzle className="h-5 w-5" />
                </span>
                <span className="rounded-full bg-brand-soft px-3 py-1 text-sm font-semibold text-brand">
                  {plugin.type === 'payment' ? t('plugins.k011') : t('plugins.k012')}
                </span>
              </div>
              <h2 className="mt-4 text-lg font-bold tracking-[-0.01em]">{plugin.name}</h2>
              {plugin.description ? (
                <p className="mt-1 text-[0.9375rem] leading-relaxed text-secondary">
                  {plugin.description}
                </p>
              ) : null}
              <dl className="mt-4 space-y-2 border-t border-border pt-4 text-sm">
                <div className="flex items-baseline justify-between gap-3">
                  <dt className="font-semibold text-secondary">{t('plugins.k008')}</dt>
                  <dd className="truncate font-mono">{plugin.code}</dd>
                </div>
                <div className="flex items-baseline justify-between gap-3">
                  <dt className="font-semibold text-secondary">{t('plugins.k009')}</dt>
                  <dd className="font-mono tabular-nums">
                    {plugin.version}
                    {plugin.need_upgrade && (
                      <span className="ml-2 rounded-full bg-warning/15 px-2 py-0.5 text-sm font-semibold text-warning">
                        {t('plugins.k030')}
                      </span>
                    )}
                  </dd>
                </div>
                <div className="flex items-baseline justify-between gap-3">
                  <dt className="font-semibold text-secondary">{t('common.status')}</dt>
                  <dd className="font-semibold">
                    {plugin.is_installed ? t('plugins.k013') : t('plugins.k014')}
                  </dd>
                </div>
                <div className="text-secondary">
                  {t('plugins.k031', {
                    v0: plugin.author || '—',
                    v1: plugin.is_protected ? t('plugins.k010') : '',
                  })}
                </div>
              </dl>
              <div className="mt-auto flex flex-wrap items-center gap-2 border-t border-border pt-4 [margin-top:auto]">
                <label className="flex min-h-11 items-center gap-2.5 pr-1 text-sm font-semibold">
                  <Switch
                    checked={plugin.is_enabled}
                    disabled={!plugin.is_installed || pluginActionPending}
                    onCheckedChange={() => { if (!pluginActionPending) toggleMutation.mutate(plugin); }}
                  />
                  {t('common.enable')}
                </label>
                <div className="ml-auto flex flex-wrap items-center gap-1.5">
                  {plugin.need_upgrade && (
                    <Button
                      type="button"
                      variant="outline"
                      disabled={pluginActionPending}
                      onClick={() => { if (!pluginActionPending) upgradeMutation.mutate(plugin); }}
                    >
                      {t('plugins.k029')}
                    </Button>
                  )}
                  {!plugin.is_installed ? (
                    <Button
                      type="button"
                      variant="outline"
                      disabled={pluginActionPending}
                      onClick={() => { if (!pluginActionPending) installMutation.mutate(plugin); }}
                    >
                      {t('plugins.k028')}
                    </Button>
                  ) : (
                    <>
                      <Button
                        type="button"
                        variant="ghost"
                        className="min-h-11 min-w-11"
                        title={t('plugins.k015')}
                        disabled={pluginActionPending}
                        onClick={() => void openConfig(plugin)}
                      >
                        <Settings2 className="h-4 w-4" />
                      </Button>
                      {!plugin.is_protected && (
                        <Button
                          type="button"
                          variant="ghost"
                          disabled={plugin.is_enabled || pluginActionPending}
                          onClick={() => { if (!pluginActionPending && window.confirm(t('common.confirmDelete'))) uninstallMutation.mutate(plugin); }}
                        >
                          {t('plugins.k027')}
                        </Button>
                      )}
                    </>
                  )}
                </div>
              </div>
            </article>
          ))}
        </div>
      )}
      <p className="text-sm font-semibold text-secondary tabular-nums">
        {t('plugins.k013')} {installedCount} / {plugins.length}
      </p>

      <Dialog
        open={drawerOpen}
        onOpenChange={(open) => {
          // C12-P2-2: closing mid-save would free the lifecycle
          // actions while the config write is still in flight.
          if (!open && saveConfigMutation.isPending) return;
          setDrawerOpen(open);
        }}
      >
        <DrawerContent className="max-w-xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>
              {editing ? t('plugins.k025', { v0: editing.name }) : t('plugins.k016')}
            </DialogTitle>
            <DialogDescription>
              {t('plugins.k026')}
            </DialogDescription>
          </DialogHeader>

          <form onSubmit={handleConfigSubmit} className="mt-5 space-y-4">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveConfigMutation.isPending} className="space-y-4 min-w-0">
            {!configLoaded ? (
              <p className="text-sm text-secondary">{t('plugins.k017')}</p>
            ) : rawConfig !== undefined ? (
              <p className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm text-amber-700 dark:text-amber-300">
                {t('plugins.k036', {
                  v0: JSON.stringify(rawConfig),
                })}
              </p>
            ) : Object.keys(configValues).length === 0 ? (
              <p className="text-sm text-secondary">{t('plugins.k018')}</p>
            ) : (
              Object.entries(configValues).map(([key, value]) => (
                <div key={key} className="space-y-2 border-t border-border pt-4 first:border-t-0 first:pt-0">
                  <Label>{key}</Label>
                  {typeof value === 'boolean' ? (
                    <Switch
                      checked={value}
                      onCheckedChange={(checked) =>
                        setConfigValues((prev) => ({ ...prev, [key]: checked }))
                      }
                    />
                  ) : typeof value === 'string' && (value.includes('\n') || value.length > 80) ? (
                    <textarea
                      rows={4}
                      className="w-full rounded-md border border-border bg-surface px-3 py-2 font-mono text-sm text-foreground outline-none focus:border-brand"
                      value={value}
                      onChange={(e) =>
                        setConfigValues((prev) => ({ ...prev, [key]: e.target.value }))
                      }
                    />
                  ) : (
                    <Input
                      className="font-mono text-sm"
                      value={configValueToString(value)}
                      onChange={(e) =>
                        setConfigValues((prev) => ({
                          ...prev,
                          [key]: coerceEditedValue(value, e.target.value),
                        }))
                      }
                    />
                  )}
                </div>
              ))
            )}

            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button
                type="button"
                variant="outline"
                disabled={saveConfigMutation.isPending}
                onClick={() => setDrawerOpen(false)}
              >
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={pluginActionPending || !configLoaded}>
                {t('themes.k004')}
              </Button>
            </div>
            </fieldset>
          </form>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
