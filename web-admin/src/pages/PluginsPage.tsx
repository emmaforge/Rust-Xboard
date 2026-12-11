import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Puzzle, Settings2 } from 'lucide-react';
import { type FormEvent, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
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
  const [configLoaded, setConfigLoaded] = useState(false);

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
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plugin/config', {
          params: { path: adminPathParams() },
          body: { code: editing?.code ?? '', config: configValues },
        }),
      ),
    onSuccess: () => {
      setDrawerOpen(false);
      invalidate();
      toast.success(t('plugins.k004'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    },
  });

  const openConfig = async (plugin: PluginInfo) => {
    setEditing(plugin);
    setConfigLoaded(false);
    setDrawerOpen(true);
    try {
      const cfg = await unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plugin/config', {
          params: { path: adminPathParams(), query: { code: plugin.code } },
        }),
      );
      setConfigValues(
        typeof cfg === 'object' && cfg !== null && !Array.isArray(cfg)
          ? (cfg as Record<string, unknown>)
          : {},
      );
    } catch {
      // Fall back to the config snapshot from the list response.
      const listed =
        typeof plugin.config === 'object' && plugin.config !== null && !Array.isArray(plugin.config)
          ? (plugin.config as Record<string, unknown>)
          : {};
      setConfigValues(listed);
    } finally {
      setConfigLoaded(true);
    }
  };

  const handleConfigSubmit = (e: FormEvent) => {
    e.preventDefault();
    saveConfigMutation.mutate();
  };

  const plugins = pluginsQuery.data ?? [];

  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('plugins.k005')}</h1>
          <p className="text-xs text-secondary">
            {t('plugins.k034')}
          </p>
        </div>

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
      </div>

      <div className="overflow-hidden rounded-xl border border-border bg-surface">
        <div className="overflow-x-auto">
          <table className="w-full text-left text-sm">
            <thead>
              <tr className="border-b border-border bg-subtle/45 text-xs font-medium text-secondary">
                <th className="px-3 py-3">{t('plugins.k007')}</th>
                <th className="px-3 py-3">{t('plugins.k008')}</th>
                <th className="px-3 py-3">{t('plugins.k006')}</th>
                <th className="px-3 py-3">{t('plugins.k009')}</th>
                <th className="px-3 py-3">{t('common.status')}</th>
                <th className="px-3 py-3">{t('common.enable')}</th>
                <th className="px-3 py-3 text-right">{t('common.actions')}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border tabular-nums">
              {pluginsQuery.isLoading ? (
                <tr>
                  <td colSpan={7} className="px-4 py-10 text-center text-secondary">
                    {t('plugins.k033')}
                  </td>
                </tr>
              ) : plugins.length === 0 ? (
                <tr>
                  <td colSpan={7} className="px-4 py-10 text-center text-secondary">
                    {t('plugins.k032')}
                  </td>
                </tr>
              ) : (
                plugins.map((plugin) => (
                  <tr key={plugin.code} className="hover:bg-subtle/35 transition-colors duration-150">
                    <td className="px-3 py-3">
                      <div className="flex items-center gap-2">
                        <Puzzle className="h-4 w-4 shrink-0 text-muted" />
                        <div>
                          <div className="font-medium text-foreground">{plugin.name}</div>
                          <div className="text-xs text-secondary">{plugin.description}</div>
                          <div className="text-[11px] text-muted">
                            {t('plugins.k031', { v0: plugin.author || '—', v1: plugin.is_protected ? t('plugins.k010') : '' })}
                          </div>
                        </div>
                      </div>
                    </td>
                    <td className="px-3 py-3 font-mono text-xs text-secondary">{plugin.code}</td>
                    <td className="px-3 py-3">
                      <span className="rounded bg-brand-soft px-2 py-0.5 text-xs font-semibold text-brand">
                        {plugin.type === 'payment' ? t('plugins.k011') : t('plugins.k012')}
                      </span>
                    </td>
                    <td className="px-3 py-3 font-mono text-xs">
                      {plugin.version}
                      {plugin.need_upgrade && (
                        <span className="ml-2 rounded bg-amber-100 px-1.5 py-0.5 text-[11px] font-semibold text-amber-700">
                          {t('plugins.k030')}
                        </span>
                      )}
                    </td>
                    <td className="px-3 py-3 text-xs text-secondary">
                      {plugin.is_installed ? t('plugins.k013') : t('plugins.k014')}
                    </td>
                    <td className="px-3 py-3">
                      <Switch
                        checked={plugin.is_enabled}
                        disabled={!plugin.is_installed || toggleMutation.isPending}
                        onCheckedChange={() => toggleMutation.mutate(plugin)}
                      />
                    </td>
                    <td className="px-3 py-3 text-right">
                      <div className="inline-flex items-center gap-1">
                        {plugin.need_upgrade && (
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            disabled={upgradeMutation.isPending}
                            onClick={() => upgradeMutation.mutate(plugin)}
                          >
                            {t('plugins.k029')}
                          </Button>
                        )}
                        {!plugin.is_installed ? (
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            disabled={installMutation.isPending}
                            onClick={() => installMutation.mutate(plugin)}
                          >
                            {t('plugins.k028')}
                          </Button>
                        ) : (
                          <>
                            <Button
                              type="button"
                              variant="ghost"
                              size="icon"
                              title={t('plugins.k015')}
                              onClick={() => void openConfig(plugin)}
                            >
                              <Settings2 className="h-3.5 w-3.5" />
                            </Button>
                            {!plugin.is_protected && (
                              <Button
                                type="button"
                                variant="ghost"
                                size="sm"
                                disabled={plugin.is_enabled || uninstallMutation.isPending}
                                onClick={() => uninstallMutation.mutate(plugin)}
                              >
                                {t('plugins.k027')}
                              </Button>
                            )}
                          </>
                        )}
                      </div>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </div>

      <Dialog open={drawerOpen} onOpenChange={setDrawerOpen}>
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
            {!configLoaded ? (
              <p className="text-xs text-secondary">{t('plugins.k017')}</p>
            ) : Object.keys(configValues).length === 0 ? (
              <p className="text-xs text-secondary">{t('plugins.k018')}</p>
            ) : (
              Object.entries(configValues).map(([key, value]) => (
                <div key={key} className="space-y-1.5">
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
                      className="w-full rounded-md border border-border bg-surface px-3 py-2 font-mono text-xs text-foreground outline-none focus:border-brand"
                      value={value}
                      onChange={(e) =>
                        setConfigValues((prev) => ({ ...prev, [key]: e.target.value }))
                      }
                    />
                  ) : (
                    <Input
                      className="font-mono text-xs"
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
              <Button type="button" variant="outline" onClick={() => setDrawerOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={saveConfigMutation.isPending || !configLoaded}>
                {t('themes.k004')}
              </Button>
            </div>
          </form>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
