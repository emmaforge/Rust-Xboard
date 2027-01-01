import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Puzzle, Settings2 } from 'lucide-react';
import { type FormEvent, useId, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { LoadError } from '@/components/LoadError';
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
import { useWriteLock } from '@/lib/use-write-lock';

type PluginInfo = Schemas['PluginInfoDto'];

function configValueToString(value: unknown): string {
  if (typeof value === 'string') return value;
  if (typeof value === 'boolean') return value ? 'true' : 'false';
  if (typeof value === 'number') return String(value);
  if (value === null || value === undefined) return '';
  return JSON.stringify(value);
}

function isConfigObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

// Keep intermediate edits such as an empty field or "12." until submit.
function configForSave(original: unknown, edits: Record<string, string | boolean>) {
  if (!isConfigObject(original)) return original;
  return Object.fromEntries(Object.entries(original).map(([key, initial]) => {
    if (!Object.hasOwn(edits, key)) return [key, initial];
    const value = edits[key];
    if (typeof initial === 'number' && typeof value === 'string' && value.trim()) {
      const parsed = Number(value);
      if (Number.isFinite(parsed)) return [key, parsed];
    }
    return [key, value];
  }));
}

export function PluginsPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [typeFilter, setTypeFilter] = useState('');
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<PluginInfo | null>(null);
  const [config, setConfig] = useState<unknown>();
  const [edits, setEdits] = useState<Record<string, string | boolean>>({});
  const [configFailed, setConfigFailed] = useState(false);
  const configSeqRef = useRef(0);
  const configOpener = useRef<HTMLButtonElement | null>(null);
  const fieldId = useId();
  const { writing, runWrite } = useWriteLock();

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
      if (config === undefined || !editing) throw new ApiRequestError(t('common.loadFailed'));
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/plugin/config', {
          params: { path: adminPathParams() },
          body: {
            code: editing.code,
            config: configForSave(config, edits),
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
    if (writing.current || pluginActionPending) return;
    // C7-P1-6: sequence guard -- a slow A response must not
    // overwrite B's config after B was opened.
    const seq = ++configSeqRef.current;
    setEditing(plugin);
    setConfig(undefined);
    setEdits({});
    setConfigFailed(false);
    setDrawerOpen(true);
    try {
      const cfg = await unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plugin/config', {
          params: { path: adminPathParams(), query: { code: plugin.code } },
        }),
      );
      if (seq === configSeqRef.current) setConfig(cfg);
    } catch {
      // A list snapshot must never be used as a writable configuration.
      if (seq === configSeqRef.current) setConfigFailed(true);
    }
  };

  const handleConfigSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!pluginActionPending && config !== undefined) void runWrite(() => saveConfigMutation.mutateAsync());
  };

  const closeConfig = () => {
    if (writing.current) return;
    ++configSeqRef.current;
    setDrawerOpen(false);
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
          <Label htmlFor="plugin-type">{t('plugins.k006')}</Label>
          <Select id="plugin-type" value={typeFilter} onChange={(e) => setTypeFilter(e.target.value)}>
            <option value="">{t('common.all')}</option>
            {(typesQuery.data ?? []).map((t) => (
              <option key={t.value} value={t.value}>
                {t.label}
              </option>
            ))}
          </Select>
          {typesQuery.isError && <LoadError query={typesQuery} compact />}
        </div>
      </div>

      {pluginsQuery.isError && <LoadError query={pluginsQuery} />}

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
              ) : pluginsQuery.isSuccess && plugins.length === 0 ? (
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
                        aria-label={t('common.enable') + ' ' + plugin.name}
                        checked={plugin.is_enabled}
                        disabled={!plugin.is_installed || pluginActionPending}
                        onCheckedChange={() => void runWrite(() => toggleMutation.mutateAsync(plugin))}
                      />
                    </td>
                    <td className="px-3 py-3 text-right">
                      <div className="inline-flex items-center gap-1">
                        {plugin.need_upgrade && (
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            disabled={pluginActionPending}
                            onClick={() => void runWrite(() => upgradeMutation.mutateAsync(plugin))}
                          >
                            {t('plugins.k029')}
                          </Button>
                        )}
                        {!plugin.is_installed ? (
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            disabled={pluginActionPending}
                            onClick={() => void runWrite(() => installMutation.mutateAsync(plugin))}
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
                              disabled={pluginActionPending}
                              onClick={(event) => {
                                configOpener.current = event.currentTarget;
                                void openConfig(plugin);
                              }}
                            >
                              <Settings2 className="h-3.5 w-3.5" />
                            </Button>
                            {!plugin.is_protected && (
                              <Button
                                type="button"
                                variant="ghost"
                                size="sm"
                                disabled={plugin.is_enabled || pluginActionPending}
                                onClick={() =>
                                  void runWrite(() =>
                                    window.confirm(t('common.confirmDelete'))
                                      ? uninstallMutation.mutateAsync(plugin)
                                      : undefined,
                                  )
                                }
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

      <Dialog open={drawerOpen} onOpenChange={(open) => { if (!open) closeConfig(); }}>
        <DrawerContent
          className="max-w-xl"
          disableOverlayDismiss
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            configOpener.current?.focus();
          }}
        >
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
            {configFailed && editing ? (
              <LoadError
                query={{ isFetching: false, refetch: () => openConfig(editing) }}
              />
            ) : config === undefined ? (
              <p role="status" className="text-xs text-secondary">{t('plugins.k017')}</p>
            ) : !isConfigObject(config) ? (
              <p className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm text-amber-700 dark:text-amber-300">
                {t('plugins.k036', {
                  v0: JSON.stringify(config),
                })}
              </p>
            ) : Object.keys(config).length === 0 ? (
              <p className="text-xs text-secondary">{t('plugins.k018')}</p>
            ) : (
              Object.entries(config).map(([key, value], index) => {
                const id = `${fieldId}-${index}`;
                const draft = Object.hasOwn(edits, key) ? edits[key] : value;
                const change = (next: boolean | string) =>
                  setEdits((prev) => ({ ...prev, [key]: next }));
                return (
                  <div key={key} className="space-y-1.5">
                    <Label htmlFor={id} className="break-all">{key}</Label>
                    {typeof value === 'boolean' ? (
                      <Switch id={id} checked={Boolean(draft)} onCheckedChange={change} />
                    ) : typeof value === 'string' &&
                      (value.includes('\n') || value.length > 80) ? (
                      <textarea
                        id={id}
                        rows={4}
                        className="w-full rounded-md border border-border bg-surface px-3 py-2 font-mono text-xs text-foreground outline-none focus:border-brand"
                        value={String(draft)}
                        onChange={(e) => change(e.target.value)}
                      />
                    ) : (
                      <Input
                        id={id}
                        className="font-mono text-xs"
                        value={configValueToString(draft)}
                        onChange={(e) => change(e.target.value)}
                      />
                    )}
                  </div>
                );
              })
            )}

            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button
                type="button"
                variant="outline"
                disabled={saveConfigMutation.isPending}
                onClick={closeConfig}
              >
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={pluginActionPending || config === undefined}>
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
