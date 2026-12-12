import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Palette, ShieldAlert, Trash2, Upload } from 'lucide-react';
import { useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  getSecurePath,
  readStoredAdminAuth,
  unwrapEnvelope,
  type Schemas,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useToast } from '@/providers/toast';
import { setAdminThemeColor } from '@/providers/theme';
import { t } from '@/i18n';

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
  const res = await fetch(
    `${baseUrl}/api/v2/${encodeURIComponent(getSecurePath())}/theme/upload`,
    { method: 'POST', headers, body: form },
  );
  const text = await res.text();
  let payload: ThemeUploadEnvelope | null = null;
  try {
    payload = JSON.parse(text) as ThemeUploadEnvelope;
  } catch {
    payload = null;
  }
  if (!res.ok || !payload || payload.status === 'fail' || payload.data === undefined) {
    throw new ApiRequestError(payload?.message ?? text ?? t('themes.k001'), res.status);
  }
  return payload.data;
}

function fieldOptions(field: ThemeField): [string, string][] {
  const raw = field.select_options as unknown;
  if (typeof raw !== 'object' || raw === null) return [];
  return Object.entries(raw as Record<string, unknown>).map(([value, label]) => [
    value,
    typeof label === 'string' ? label : value,
  ]);
}

function ThemeConfigEditor({
  theme,
  onSaved,
}: {
  theme: ThemeInfo;
  onSaved: () => void;
}) {
  const toast = useToast();
  const [draft, setDraft] = useState<Record<string, string>>(() => {
    const next: Record<string, string> = {};
    for (const field of theme.configs) {
      const value = (theme.config as Record<string, unknown>)[field.field_name];
      next[field.field_name] = typeof value === 'string' ? value : '';
    }
    return next;
  });

  const saveMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/theme/saveThemeConfig', {
          params: { path: adminPathParams() },
          body: { name: theme.name, config: draft },
        }),
      ),
    onSuccess: () => {
      toast.success(t('themes.k028', { v0: theme.name }));
      if (typeof draft.theme_color === 'string') setAdminThemeColor(draft.theme_color);
      onSaved();
    },
    onError: (err) =>
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  if (theme.configs.length === 0) {
    return <p className="text-sm text-muted">{t('themes.k002')}</p>;
  }

  return (
    <div className="space-y-4">
      {theme.configs.map((field) => {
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
                value={value}
                onChange={(e) => set(e.target.value)}
              >
                {fieldOptions(field).map(([optionValue, optionLabel]) => (
                  <option key={optionValue} value={optionValue}>
                    {optionLabel}
                  </option>
                ))}
              </Select>
            ) : field.field_type === 'textarea' ? (
              <Textarea
                id={`theme-config-${field.field_name}`}
                value={value}
                rows={4}
                placeholder={field.placeholder || undefined}
                onChange={(e) => set(e.target.value)}
              />
            ) : (
              <Input
                id={`theme-config-${field.field_name}`}
                value={value}
                placeholder={field.placeholder || undefined}
                onChange={(e) => set(e.target.value)}
              />
            )}
          </div>
        );
      })}
      {theme.configs.some((f) => f.field_name === 'custom_html') && (
        <p className="text-xs text-muted">
          {t('themes.k024')}
        </p>
      )}
      <Button
        type="button"
        disabled={saveMutation.isPending}
        onClick={() => saveMutation.mutate()}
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
  const [selectedName, setSelectedName] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);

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

  const handleUpload = async (file: File) => {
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
          <Button type="button" disabled={uploading} onClick={() => fileRef.current?.click()}>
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
                <button
                  key={theme.name}
                  type="button"
                  onClick={() => setSelectedName(theme.name)}
                  className={`w-full rounded-xl border p-4 text-left transition-colors ${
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
                    {!isActive && (
                      <Button
                        type="button"
                        size="sm"
                        disabled={switchMutation.isPending}
                        onClick={() => switchMutation.mutate(theme.name)}
                      >
                        {t('themes.k018')}
                      </Button>
                    )}
                    {theme.can_delete && (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        disabled={deleteMutation.isPending}
                        onClick={() => {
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
                </button>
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
                    onSaved={invalidate}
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
