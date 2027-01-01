import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Palette, ShieldAlert, Trash2, Upload } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  fetchWithTimeout,
  getSecurePath,
  ADMIN_UNAUTHORIZED_EVENT,
  readStoredAdminAuth,
  unwrapEnvelope,
  writeStoredAdminAuth,
  type Schemas,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useToast } from '@/providers/toast';
import { setAdminThemeColor } from '@/providers/theme';
import { t } from '@/i18n';
import { useActionMutex, useMutexPending, useMutexPendingList, type ActionMutex } from '@/lib/use-action-mutex';

type ThemeInfo = Schemas['ThemeInfoDto'];
type ThemeField = ThemeInfo['configs'][number];

/// Client-side theme-zip size cap — must match the server cap
/// `MAX_THEME_ARCHIVE_BYTES` (10 MiB) in `crates/core/src/services/theme.rs`.
const MAX_THEME_ZIP_BYTES = 10 * 1024 * 1024;

interface ThemeUploadEnvelope {
  status?: string;
  message?: string;
  data?: ThemeInfo;
}

async function uploadThemeZip(file: File): Promise<ThemeInfo> {
  const baseUrl = import.meta.env.VITE_API_BASE_URL ?? '';
  const form = new FormData();
  form.append('file', file, file.name);
  const headers = new Headers();
  const session = readStoredAdminAuth();
  if (session?.authData) {
    headers.set('Authorization', session.authData);
  }
  const res = await fetchWithTimeout(
    `${baseUrl}/api/v2/${encodeURIComponent(getSecurePath())}/theme/upload`,
    {
      method: 'POST',
      headers,
      body: form,
    },
    60_000,
  );
  const text = await res.text();
  // Round-8 C8-P2-6: mirror the API client session handling --
  // an expired session on upload must clear auth, not toast raw.
  if (res.status === 401) {
    writeStoredAdminAuth(null);
    window.dispatchEvent(new CustomEvent(ADMIN_UNAUTHORIZED_EVENT));
  } else if (res.status === 403) {
    try {
      const parsed = JSON.parse(text) as { code?: unknown };
      if (parsed.code === 403000 || parsed.code === '403000') {
        writeStoredAdminAuth(null);
        window.dispatchEvent(new CustomEvent(ADMIN_UNAUTHORIZED_EVENT));
      }
    } catch {
      // business refusal, keep session
    }
  }
  let payload: ThemeUploadEnvelope | null = null;
  try {
    payload = JSON.parse(text) as ThemeUploadEnvelope;
  } catch {
    payload = null;
  }
  if (!res.ok || !payload || payload.status === 'fail' || payload.data === undefined) {
    // Never dump a raw (possibly HTML) response body into a toast.
    throw new ApiRequestError(
      payload?.message ?? `${t('themes.k001')} (HTTP ${res.status})`,
      res.status,
    );
  }
  return payload.data;
}

// R7/C2-L1: custom_html case/camel variants are also removed.
function isCustomHtmlField(name: string): boolean {
  return name.replace(/[^a-zA-Z0-9]/g, '').toLowerCase() === 'customhtml';
}

function fieldOptions(field: ThemeField): [string, string][] {
  const raw = field.select_options as unknown;
  if (typeof raw !== 'object' || raw === null) return [];
  return Object.entries(raw as Record<string, unknown>).map(([value, label]) => [
    value,
    typeof label === 'string' ? label : value,
  ]);
}

function themeDraft(theme: ThemeInfo): Record<string, string> {
  const next: Record<string, string> = {};
  const cfg =
    theme.config && typeof theme.config === 'object' &&
    !Array.isArray(theme.config)
      ? (theme.config as Record<string, unknown>)
      : {};
  for (const field of theme.configs.filter((f) => !isCustomHtmlField(f.field_name))) {
    const value = cfg[field.field_name];
    next[field.field_name] = typeof value === 'string' ? value : '';
  }
  return next;
}

function updatedConfig(stored: unknown, initial: Record<string, string>, draft: Record<string, string>) {
  const edits = Object.entries(draft).filter(([key, value]) => initial[key] !== value);
  if (!stored || typeof stored !== 'object' || Array.isArray(stored)) {
    return edits.length ? Object.fromEntries(edits) : stored;
  }
  // Preserve unknown and non-string settings unless explicitly edited.
  const entries = Object.entries(stored).filter(([key]) => !isCustomHtmlField(key));
  return Object.fromEntries([...entries, ...edits]);
}

function ThemeConfigEditor({
  theme,
  isActive,
  onSaved,
  actionPending,
  mutex,
  onDirtyChange,
}: {
  theme: ThemeInfo;
  isActive: boolean;
  onSaved: (config: unknown) => void;
  // Round-14 C14-P2-1: config save registers in the shared
  // mutex under this theme's own id; cleanup unregisters only
  // that entry, so switching selection mid-save cannot clear
  // the pending state and unmask delete/switch/upload.
  actionPending: boolean;
  mutex: ActionMutex;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const toast = useToast();
  const [draft, setDraft] = useState<Record<string, string>>(() => themeDraft(theme));
  const externalDraftJson = JSON.stringify(themeDraft(theme));

  const initial = useRef(draft);
  const saveMutation = useMutation({
    mutationFn: async (snapshot: Record<string, string>) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/theme/saveThemeConfig', {
          params: { path: adminPathParams() },
          body: {
            name: theme.name,
            config: updatedConfig(theme.config, initial.current, snapshot),
          },
        }),
      ),
    onSuccess: (config) => {
      const saved = themeDraft({ ...theme, config });
      initial.current = saved;
      setDraft(saved);
      toast.success(t('themes.k028', { v0: theme.name }));
      if (isActive && typeof saved.theme_color === 'string') setAdminThemeColor(saved.theme_color);
      onSaved(config);
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  // C15-P1-1: shared child registration (stable handle, layout effect).
  useMutexPending(mutex, `theme-config:${theme.name}`, saveMutation.isPending);
  // C15-P2-4 (`round15_theme_dirty_guard`): dirty draft blocks
  // upload/switch/delete/select in the parent (save stays live).
  const dirty = JSON.stringify(draft) !== JSON.stringify(initial.current);
  // External refresh (window-focus refetch / another admin)
  // syncs a CLEAN editor only; a dirty draft is never remounted
  // or overwritten (`round16_theme_dirty_key`).
  useEffect(() => {
    if (!dirty && externalDraftJson !== JSON.stringify(initial.current)) {
      initial.current = JSON.parse(externalDraftJson) as Record<string, string>;
      setDraft(initial.current);
    }
  }, [dirty, externalDraftJson]);
  useEffect(() => {
    onDirtyChange(dirty);
    return () => onDirtyChange(false);
  }, [dirty, onDirtyChange]);

  if (theme.configs.length === 0) {
    return <p className="text-sm text-muted">{t('themes.k002')}</p>;
  }

  return (
    <div className="space-y-4">
      <p className="text-sm text-secondary">{t('themes.k029')}</p>
      {!(theme.config && typeof theme.config === 'object' &&
        !Array.isArray(theme.config)) && (
        <p className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm text-amber-700 dark:text-amber-300">
          {t('themes.k030')}
        </p>
      )}
      {theme.configs.filter((f) => !isCustomHtmlField(f.field_name)).map((field) => {
        const value = draft[field.field_name] ?? '';
        const set = (next: string) =>
          setDraft((prev) => ({ ...prev, [field.field_name]: next }));
        return (
          <div key={field.field_name} className="space-y-1.5">
            <Label htmlFor={`theme-config-${field.field_name}`}>
              {field.label || field.field_name}
            </Label>
            {field.field_type === 'select' ? (
              <Select
                id={`theme-config-${field.field_name}`}
                disabled={saveMutation.isPending}
                value={value}
                onChange={(e) => set(e.target.value)}
              >
                {value !== '' &&
                  !fieldOptions(field).some(([ov]) => ov === value) && (
                    <option value={value}>{value}</option>
                  )}
                {fieldOptions(field).map(([optionValue, optionLabel]) => (
                  <option key={optionValue} value={optionValue}>
                    {optionLabel}
                  </option>
                ))}
              </Select>
            ) : field.field_type === 'textarea' ? (
              <Textarea
                id={`theme-config-${field.field_name}`}
                disabled={saveMutation.isPending}
                value={value}
                rows={4}
                placeholder={field.placeholder || undefined}
                onChange={(e) => set(e.target.value)}
              />
            ) : (
              <Input
                id={`theme-config-${field.field_name}`}
                disabled={saveMutation.isPending}
                value={value}
                placeholder={field.placeholder || undefined}
                onChange={(e) => set(e.target.value)}
              />
            )}
          </div>
        );
      })}
      <Button
        type="button"
        disabled={actionPending}
        onClick={() => {
          if (!actionPending) saveMutation.mutate({ ...draft });
        }}
      >
        {saveMutation.isPending ? t('themes.k003') : t('themes.k004')}
      </Button>
    </div>
  );
}

export function ThemesPage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const fileRef = useRef<HTMLInputElement>(null);
  const [uploading, setUploading] = useState(false);
  const themeMutex = useActionMutex();
  const [selectedName, setSelectedName] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);
  const [configDirty, setConfigDirty] = useState(false);
  // Round-9 §④: armed delete expires after 5s like Orders.
  useEffect(() => {
    if (!confirmDelete) return;
    const timer = window.setTimeout(() => setConfirmDelete(null), 5000);
    return () => window.clearTimeout(timer);
  }, [confirmDelete]);

  const themesQuery = useQuery({
    queryKey: ['admin', 'themes'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/theme/getThemes', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'themes'] });
  };

  const switchMutation = useMutation({
    mutationFn: async (name: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/theme/switchTheme', {
          params: { path: adminPathParams() },
          body: { name },
        }),
      ),
    onSuccess: (theme) => {
      toast.success(t('themes.k027', { v0: theme.name }));
      const config = (theme.config ?? {}) as Record<string, unknown>;
      setAdminThemeColor(typeof config.theme_color === 'string' ? config.theme_color : 'default');
      invalidate();
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('themes.k005')),
  });

  const deleteMutation = useMutation({
    mutationFn: async (name: string) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/theme/delete', {
          params: { path: adminPathParams() },
          body: { name },
        }),
      ),
    onSuccess: (_ok, name) => {
      toast.success(t('themes.k026', { v0: name }));
      setConfirmDelete(null);
      if (selectedName === name) setSelectedName(null);
      invalidate();
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('plans.k008')),
  });

  // Round-14 C14-P2-1: generic mutex (upload + switch + delete
  // registered here; config editor registers itself by theme).
  const themeActionPending = useMutexPendingList(themeMutex, 'themes', [
    uploading,
    switchMutation.isPending,
    deleteMutation.isPending,
  ]);

  const handleUpload = async (file: File) => {
    if (themeActionPending || configDirty) return;
    if (!file.name.toLowerCase().endsWith('.zip')) {
      toast.error(t('themes.k006'));
      return;
    }
    // R-L28: client-side cap matching the server's 10 MiB archive limit
    // (`MAX_THEME_ARCHIVE_BYTES` in crates/core/src/services/theme.rs) —
    // fail fast instead of uploading a package the server will reject.
    if (file.size > MAX_THEME_ZIP_BYTES) {
      toast.error(t('themes.k007'));
      return;
    }
    setUploading(true);
    try {
      const theme = await uploadThemeZip(file);
      toast.success(t('themes.k025', { v0: theme.name, v1: theme.version }));
      invalidate();
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('themes.k001'));
    } finally {
      setUploading(false);
      if (fileRef.current) fileRef.current.value = '';
    }
  };

  const themes = themesQuery.data?.themes ?? [];
  const active = themesQuery.data?.active ?? 'Xboard';
  const selected = themes.find((t) => t.name === selectedName) ?? null;

  return (
    <div className="space-y-6">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold">{t('themes.k008')}</h1>
          <p className="mt-1 text-sm text-muted">
            {t('themes.k023')}
          </p>
        </div>
        <div>
          <input
            ref={fileRef}
            type="file"
            accept=".zip,application/zip"
            className="hidden"
            onChange={(e) => {
              const file = e.target.files?.[0];
              if (file) void handleUpload(file);
            }}
          />
          <Button type="button" disabled={themeActionPending || configDirty} onClick={() => { if (!themeActionPending && !configDirty) fileRef.current?.click(); }}>
            <Upload className="h-4 w-4" />
            {uploading ? t('themes.k009') : t('themes.k010')}
          </Button>
        </div>
      </div>

      <div className="flex items-start gap-3 rounded-xl border border-warning/40 bg-warning/5 p-4 text-sm">
        <ShieldAlert className="mt-0.5 h-4 w-4 shrink-0 text-warning" />
        <p className="text-secondary">
          {t('themes.k022')}
        </p>
      </div>

      {themesQuery.isPending ? (
        <p className="text-sm text-muted">{t('themes.k011')}</p>
      ) : themesQuery.isError ? (
        <p className="text-sm text-danger">{t('themes.k012')}</p>
      ) : (
        <div className="grid gap-4 lg:grid-cols-2">
          <div className="space-y-3">
            {themes.map((theme) => {
              const isActive = theme.name === active;
              return (
                <article
                  key={theme.name}
                  role="button"
                  tabIndex={0}
                  aria-pressed={selectedName === theme.name}
                  onClick={() => { if (!themeActionPending && !(configDirty && selectedName !== theme.name)) setSelectedName(theme.name); }}
                  onKeyDown={(e) => { if (e.target === e.currentTarget && !themeActionPending && !(configDirty && selectedName !== theme.name) && (e.key === 'Enter' || e.key === ' ')) { e.preventDefault(); setSelectedName(theme.name); } }}
                  className={`w-full cursor-pointer rounded-xl border p-4 text-left transition-colors ${
                    selectedName === theme.name
                      ? 'border-brand bg-brand-soft/40'
                      : 'border-border bg-surface hover:border-muted/50'
                  }`}
                >
                  <div className="flex items-start justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <Palette className="h-4 w-4 text-brand" />
                      <span className="font-medium">{theme.name}</span>
                      <span className="text-xs text-muted">v{theme.version}</span>
                    </div>
                    <div className="flex items-center gap-1.5">
                      {theme.is_system && (
                        <span className="rounded bg-subtle px-2 py-0.5 text-xs text-secondary">
                          {t('themes.k021')}
                        </span>
                      )}
                      {isActive && (
                        <span className="rounded bg-success/10 px-2 py-0.5 text-xs text-success">
                          {t('themes.k020')}
                        </span>
                      )}
                      {!theme.integrity_ok && (
                        <span className="rounded bg-danger/10 px-2 py-0.5 text-xs text-danger">
                          {t('themes.k019')}
                        </span>
                      )}
                    </div>
                  </div>
                  {theme.description && (
                    <p className="mt-1.5 text-sm text-secondary">{theme.description}</p>
                  )}
                  <div className="mt-3 flex flex-wrap gap-2" onClick={(e) => e.stopPropagation()}>
                    {!isActive && theme.integrity_ok && (
                      <Button
                        type="button"
                        size="sm"
                        disabled={themeActionPending || configDirty}
                        onClick={() => { if (!themeActionPending && !configDirty) switchMutation.mutate(theme.name); }}
                      >
                        {t('themes.k018')}
                      </Button>
                    )}
                    {theme.can_delete && (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        disabled={themeActionPending || configDirty}
                        onClick={() => {
                          if (themeActionPending || configDirty) return;
                          if (confirmDelete === theme.name) {
                            deleteMutation.mutate(theme.name);
                          } else {
                            setConfirmDelete(theme.name);
                          }
                        }}
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                        {confirmDelete === theme.name ? t('themes.k013') : t('common.delete')}
                      </Button>
                    )}
                    {!theme.integrity_ok && !theme.is_system && (
                      <span className="self-center text-xs text-danger">
                        {t('themes.k017')}
                      </span>
                    )}
                  </div>
                </article>
              );
            })}
          </div>

          <div className="rounded-xl border border-border bg-surface p-4">
            {selected ? (
              <>
                <h2 className="font-medium">{t('themes.k016', { v0: selected.name })}</h2>
                <p className="mt-1 text-xs text-muted">
                  {t('themes.k015')}
                </p>
                <div className="mt-4">
                  <ThemeConfigEditor
                    key={selected.name}
                    theme={selected}
                    isActive={selected.name === active}
                    onSaved={(config) => {
                      // Publish the acknowledged value before the background refetch.
                      queryClient.setQueryData<Schemas['ThemeListResponse']>(['admin', 'themes'], (old) =>
                        old && {
                          ...old,
                          themes: old.themes.map((item) =>
                            item.name === selected.name ? { ...item, config } : item,
                          ),
                        },
                      );
                      invalidate();
                    }}
                    actionPending={themeActionPending}
                    mutex={themeMutex}
                    onDirtyChange={setConfigDirty}
                  />
                </div>
              </>
            ) : (
              <p className="text-sm text-muted">
                {t('themes.k014')}
              </p>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
