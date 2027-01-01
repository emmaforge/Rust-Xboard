import { pollingInterval } from '@/lib/polling';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Copy, Database, Eye, EyeOff, Mail, RefreshCw, RotateCcw, Save, Send } from 'lucide-react';
import { useEffect, useId, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  getSecurePath,
  apiClient,
  setSecurePath,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { TwoFactorSection } from '@/components/TwoFactorSection';
import { LoadError } from '@/components/LoadError';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Tabs, Switch, TabsContent, TabsList, TabsTrigger } from '@/components/ui/controls';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { copyTextToClipboard } from '@/lib/clipboard';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';
import { useWriteLock } from '@/lib/use-write-lock';

type ConfigRecord = Record<string, unknown>;
type StepUpCreds = { password: string; code?: string };
// R3 P1-19: config keys whose CHANGE requires step-up (mirrors the
// backend sensitive_config_change list; backend is authoritative).
const SENSITIVE_CONFIG_KEYS = new Set([
  'server_token',
  'secure_path',
  'frontend_admin_path',
  'subscribe_path',
  'telegram_bot_token',
  'telegram_webhook_url',
  'telegram_webhook_secret',
  'email_password',
  'recaptcha_key',
  'recaptcha_v3_secret_key',
  'turnstile_secret_key',
  'safe_mode_enable',
]);

// C15-P2-6 (`round15_config_numeric_strict`): ranges mirror
// backend validate_config_value; raw text is kept while typing
// and converted strictly at save (empty/fraction/negative/
// out-of-range aborts instead of silently becoming 0).
const CONFIG_NUMERIC_RANGES: Record<string, [number, number]> = {
  try_out_hour: [0, 24 * 365],
  ticket_image_retention_days: [0, 3650],
  admin_session_ttl_hours: [1, 168],
  admin_session_idle_minutes: [5, 1440],
  register_limit_count: [1, 10000],
  register_limit_expire: [1, 43200],
  password_limit_count: [1, 10000],
  password_limit_expire: [1, 43200],
  server_pull_interval: [5, 86400],
  server_push_interval: [5, 86400],
  invite_commission: [0, 100],
  invite_gen_limit: [0, 10000],
  commission_withdraw_limit: [0, 100000000],
};
function parseConfigNumeric(key: string, raw: unknown): number | null {
  const range = CONFIG_NUMERIC_RANGES[key];
  if (!range) return null;
  const text = typeof raw === 'number' ? String(raw) : typeof raw === 'string' ? raw.trim() : '';
  if (!/^\d+$/.test(text)) return null;
  const n = Number(text);
  return n >= range[0] && n <= range[1] ? n : null;
}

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

function asArrayStr(val: unknown): string {
  if (Array.isArray(val)) return val.map(String).join(', ');
  if (typeof val === 'string') return val;
  return '';
}

// Round-29 C29-P2-2 (`round29_settings_dirty_omit`):
// ONE dirty computation shared by the banner and save.
// Save omits untouched dirty keys (raw stored shape is
// preserved, as k236 promises); the banner excludes
// keys being edited (not stored dirt) and marks keys
// with no rendered field. Ranges: reset 0-5 / device
// 0-3 mirror the backend (C29-P2-3).
const SETTINGS_NON_RENDERED_KEYS = new Set([
  'windows_version', 'windows_download_url', 'macos_version',
  'macos_download_url', 'android_version', 'android_download_url',
  'frontend_theme', 'frontend_theme_sidebar', 'frontend_theme_header',
  'frontend_theme_color', 'device_limit_mode',
  // Round-30 C30-P2-3 (`round30_non_rendered_keys`):
  // align with the actual rendered surface --
  // frontend_background_url(_mobile) ARE rendered (site
  // tab) and were mis-marked; the keys below have no
  // Settings field (other pages / dedicated endpoints /
  // no field at all) and were missing the k238 mark.
  'ip_ban_enable', 'ip_ban_probe_threshold',
  'ip_ban_login_threshold', 'ip_ban_node_key_threshold',
  'ip_ban_window_minutes', 'ip_ban_minutes',
  'ip_ban_whitelist', 'login_popup_notice_id',
  'email_gmail_limit_enable', 'recaptcha_v3_site_key',
  'recaptcha_v3_score_threshold', 'redis_cache_enable',
  'redis_cluster_enable', 'subscribe_template_clash',
  'subscribe_template_stash', 'subscribe_template_surge',
  'subscribe_template_surfboard',
  'new_order_event_id', 'renew_order_event_id', 'change_order_event_id',
  'invite_never_expire', 'commission_distribution_enable',
  'default_remind_expire', 'default_remind_traffic',
  'admin_captcha_enable_explicit', 'recaptcha_enable',
]);
function settingsDirtyConfig(
  formState: Record<string, unknown>,
  rawKeys: unknown,
  planIds: number[] | null,
): { keys: Set<string>; entries: Map<string, string> } {

  const boolKeys = new Set([
    'invite_force', 'invite_never_expire',
    'commission_first_time_enable', 'commission_auto_check_enable',
    'withdraw_close_enable', 'commission_distribution_enable',
    'ticket_must_wait_reply', 'ticket_image_upload_enable',
    'plan_change_enable', 'surplus_enable',
    'show_info_to_server_enable', 'show_protocol_to_server_enable',
    'default_remind_expire', 'default_remind_traffic',
    'server_ws_enable', 'fast_cutoff_enable',
    'real_ip_resolve_enable', 'node_auth_require_machine_token',
    'redis_cache_enable', 'redis_cluster_enable',
    'remind_mail_enable', 'telegram_bot_enable', 'email_verify',
    'login_with_mail_link_enable', 'safe_mode_enable',
    'email_whitelist_enable', 'email_gmail_limit_enable',
    'captcha_enable', 'admin_captcha_enable',
    'admin_captcha_enable_explicit', 'register_limit_by_ip_enable',
    'password_limit_enable', 'ip_ban_enable', 'recaptcha_enable',
  ]);
  const numericRanges: Record<string, [number, number]> = {
    ...CONFIG_NUMERIC_RANGES,
    force_https: [0, 1],
    stop_register: [0, 1],
    login_popup_notice_id: [-1, Number.MAX_SAFE_INTEGER],
    reset_traffic_method: [0, 5],
    new_order_event_id: [0, Number.MAX_SAFE_INTEGER],
    renew_order_event_id: [0, Number.MAX_SAFE_INTEGER],
    change_order_event_id: [0, Number.MAX_SAFE_INTEGER],
    device_limit_mode: [0, 3],
    commission_distribution_l1: [0, 100],
    commission_distribution_l2: [0, 100],
    commission_distribution_l3: [0, 100],
    ip_ban_probe_threshold: [1, 10000],
    ip_ban_login_threshold: [1, 10000],
    ip_ban_node_key_threshold: [1, 10000],
    ip_ban_window_minutes: [1, 1440],
    ip_ban_minutes: [1, 43200],
  };
  const asInt = (v: unknown): number | null => {
    if (typeof v === 'number') return Number.isInteger(v) ? v : null;
    if (typeof v === 'string' && /^-?\d+$/.test(v.trim())) {
      return Number(v.trim());
    }
    return null;
  };
  const entries = new Map<string, string>();
  const listed = new Set<string>();
  for (const [k, v] of Object.entries(formState)) {
    if (v === null || v === undefined) continue;
    if (k.endsWith('_text')) continue;
    let dirty = false;
    if (k in numericRanges) {
      const n = asInt(v);
      const [lo, hi] = numericRanges[k];
      dirty = n === null || n < lo || n > hi;
    } else if (
      boolKeys.has(k) ||
      k.endsWith('_enable') ||
      k.endsWith('_only') ||
      k.endsWith('_enabled')
    ) {
      dirty = !(typeof v === 'boolean' || v === 0 || v === 1);
    } else if (k === 'try_out_plan_id') {
      const n = asInt(v);
      dirty =
        n === null ||
        n < 0 ||
        (n !== 0 && planIds !== null && !planIds.includes(n));
    } else if (k === 'email_port') {
      if (v !== '') {
        const n = asInt(v);
        dirty = n === null || n < 1 || n > 65535;
      }
    } else if (
      k === 'captcha_type' ||
      k === 'email_encryption'
    ) {
      const options: Record<string, string[]> = {
        captcha_type: ['turnstile', 'recaptcha', 'recaptcha-v3'],
        email_encryption: ['tls', 'ssl', ''],
      };
      dirty = !options[k].includes(String(v));
    } else if (
      k === 'email_whitelist_suffix' ||
      k === 'commission_withdraw_method'
    ) {
      dirty = Array.isArray(v)
        ? v.some(
            (el) =>
              typeof el !== 'string' ||
              el !== el.trim() ||
              el.includes(',') ||
              el === '',
          )
        : typeof v !== 'string';
    } else {
      dirty = typeof v !== 'string';
    }
    if (dirty) {
      entries.set(k, `${k}=${JSON.stringify(v)}`);
      listed.add(k);
    }
  }
  if (Array.isArray(rawKeys)) {
    for (const k of rawKeys) {
      if (typeof k === 'string' && !listed.has(k)) {
        entries.set(k, t('settings.k237', { v0: k }));
        listed.add(k);
      }
    }
  }
  return { keys: listed, entries };
}

export function SettingsPage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const fieldId = useId();
  const { writing: configWriting, runWrite: runConfigWrite } = useWriteLock();
  const { writing: mailWriting, runWrite: runMailWrite } = useWriteLock();

  const [formState, setFormState] = useState<Record<string, unknown>>({});
  // R3 C-M4: keys the operator has edited since the last fetch.
  // A config refetch (after any tab save, window refocus) used to
  // rebuild formState wholesale and wipe unsaved edits in other
  // tabs. Fetched values now only fill non-dirty keys; saving a
  // tab clears its keys from the dirty set.
  const dirtyKeysRef = useRef<Set<string>>(new Set());
  const formStateRef = useRef<Record<string, unknown>>({});
  formStateRef.current = formState;
  const mailTplDirtyRef = useRef(false);
  const mailTplRef = useRef({ name: 'verify', subject: '', content: '' });
  // M1 (re-audit of 05046f9): the fetched `admin_captcha_enable` value
  // is the EFFECTIVE admin switch (it follows the user switch when
  // never explicitly saved). Only send the key on save when the
  // operator actually changed it from the fetched value — echoing
  // the displayed effective value back would persist it as an
  // explicit row and silently pin the switch, re-creating the
  // default-insecure admin login. P3-L4: toggling twice (back to the
  // fetched value) clears the touched flag again. Reset whenever the
  // config reloads.
  const [adminCaptchaTouched, setAdminCaptchaTouched] = useState(false);
  const [fetchedAdminCaptcha, setFetchedAdminCaptcha] = useState<boolean | null>(null);
  // `node_auth_require_machine_token` is a protected config key: it is
  // never sent through the generic config save. Track the fetched
  // value so saving the node-communication tab only asks for the
  // admin password (dedicated endpoint) when the switch changed.
  const [fetchedNodeAuthRequireMachineToken, setFetchedNodeAuthRequireMachineToken] = useState<
    boolean | null
  >(null);
  const [nodeAuthDialogOpen, setNodeAuthDialogOpen] = useState(false);
  // Round-10 C10-P1-3: in-flight guard for the node-auth confirm
  // (Enter key bypassed the button's disabled state).
  const [nodeAuthPending, setNodeAuthPending] = useState(false);
  const nodeAuthPendingRef = useRef(false);
  const [nodeAuthPassword, setNodeAuthPassword] = useState('');
  const [nodeAuthCode, setNodeAuthCode] = useState('');
  // R3 P1-19 step-up dialog: pending sensitive action awaiting
  // password (+2FA code when enabled).
  const [stepUpAction, setStepUpAction] = useState<
    ((creds: StepUpCreds) => Promise<void>) | null
  >(null);
  const stepUpActionRef = useRef<((creds: StepUpCreds) => Promise<void>) | null>(null);
  const [stepUpPassword, setStepUpPassword] = useState('');
  const [stepUpCode, setStepUpCode] = useState('');
  const [stepUpPending, setStepUpPending] = useState(false);
  const [selectedMailTpl, setSelectedMailTpl] = useState<string>('verify');
  const [mailSubject, setMailSubject] = useState('');
  const [mailContent, setMailContent] = useState('');
  mailTplRef.current = { name: selectedMailTpl, subject: mailSubject, content: mailContent };
  // The old top "启用管理员双因素认证" toggle is gone (removed
  // 2026-12-09: it duplicated the 2FA section below). All 2FA control
  // lives in <TwoFactorSection /> now: the site-wide master switch
  // plus the per-admin bind / re-enable / rebind flows. The
  // `admin_two_factor_enabled` setting itself is untouched — the
  // master switch in the section below is its only writer.

  const configQuery = useQuery({
    queryKey: ['admin', 'config'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/config/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const plansQuery = useQuery({
    queryKey: ['admin', 'plans'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plan/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const mailTemplatesQuery = useQuery({
    queryKey: ['admin', 'mail-templates'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/mail/template/list', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const mailTemplateDetailQuery = useQuery({
    queryKey: ['admin', 'mail-template', selectedMailTpl],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/mail/template/get', {
          params: { path: adminPathParams(), query: { name: selectedMailTpl } },
        }),
      ),
    enabled: Boolean(selectedMailTpl),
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
    merged.email_whitelist_suffix_text = asArrayStr(merged.email_whitelist_suffix);
    merged.commission_withdraw_method_text = asArrayStr(merged.commission_withdraw_method);
    setFormState((prev) => {
      const next = { ...merged };
      for (const k of dirtyKeysRef.current) {
        if (k in prev) next[k] = prev[k];
      }
      return next;
    });
    const fetchedCaptcha = asBool(merged.admin_captcha_enable);
    setFetchedAdminCaptcha(fetchedCaptcha);
    // Round-6 V5 (C-M5): refetch must not silently swallow an
    // unsaved captcha toggle; touched follows the dirty value.
    setAdminCaptchaTouched(
      dirtyKeysRef.current.has('admin_captcha_enable') &&
        asBool(formStateRef.current.admin_captcha_enable) !== fetchedCaptcha,
    );
    setFetchedNodeAuthRequireMachineToken(asBool(merged.node_auth_require_machine_token));
  }, [configQuery.data]);

  useEffect(() => {
    if (mailTemplateDetailQuery.data && !mailTplDirtyRef.current) {
      setMailSubject(mailTemplateDetailQuery.data.subject);
      setMailContent(mailTemplateDetailQuery.data.content);
    }
  }, [mailTemplateDetailQuery.data]);
  // Switching template is an explicit reload: drop the dirty guard.
  useEffect(() => {
    mailTplDirtyRef.current = false;
  }, [selectedMailTpl]);

  const setField = (key: string, value: unknown) => {
    dirtyKeysRef.current.add(key);
    setFormState((prev) => ({ ...prev, [key]: value }));
  };

  // `app_url`: bare origin, or origin + frontend entry path for a
  // hash-routed SPA (e.g. https://panel.example.com/app/). The
  // backend enforces the same allowlist; mirror it here so a bad
  // value is rejected in place. Path segments are [A-Za-z0-9._~-]
  // joined by single slashes — no //, .., backslash or % escapes.
  const isValidAppUrl = (raw: unknown) => {
    const s = typeof raw === 'string' ? raw.trim() : '';
    if (s === '') return true;
    if (s.length > 2048 || /[\s\\]/.test(s) || s.includes('?') || s.includes('#')) {
      return false;
    }
    try {
      const u = new URL(s);
      if (u.protocol !== 'http:' && u.protocol !== 'https:') return false;
      if (u.hostname === '' || u.username !== '' || u.password !== '') return false;
      if (u.search !== '' || u.hash !== '') return false;
      const rawPath = s.slice(s.indexOf('://') + 3).replace(/^[^/]*/, '');
      if (rawPath.length > 512) return false;
      if (rawPath === '' || rawPath === '/') return true;
      return rawPath
        .replace(/^\/+|\/+$/g, '')
        .split('/')
        .every(
          (seg) =>
            seg !== '' && seg !== '.' && seg !== '..' && /^[A-Za-z0-9._~-]+$/.test(seg),
        );
    } catch {
      return false;
    }
  };

  const saveConfigMutation = useMutation({
    // Round-14 C14-P2-5: snapshot at submit; onSuccess clears
    // dirty only for keys unchanged while saving.
    onMutate: () => ({ snapshot: { ...formStateRef.current } }),
    mutationFn: async (input: { keys: string[]; stepUp?: StepUpCreds }) => {
      const keys = input.keys;
      const payload: Record<string, unknown> = {};
      // Round-29 C29-P2-2 (`round29_settings_dirty_omit`):
      // untouched dirty keys are omitted so the stored raw
      // shape survives a neighbouring-field save (k236
      // promise); editing the key itself sends the fix.
      const dirtyStored = settingsDirtyConfig(
        formState,
        (configQuery.data as Record<string, unknown> | undefined)
          ?._dirty_raw_keys,
        plansQuery.isSuccess
          ? (plansQuery.data ?? []).map((p) => p.id)
          : plansQuery.isError
            ? [] // round30_try_out_plans_error: unknown != valid
            : null,
      ).keys;
      for (const k of keys) {
        // Round-30 C30-P2-2 (`round30_dirty_text_alias`):
        // array keys are edited via their `_text` alias;
        // that counts as touching the key, else the omit
        // swallowed the admin's fix and success toast lied.
        const touched =
          dirtyKeysRef.current.has(k) || dirtyKeysRef.current.has(`${k}_text`);
        if (dirtyStored.has(k) && !touched) continue;
        if (k === 'email_whitelist_suffix' || k === 'commission_withdraw_method') {
          // Round-24 form3: untouched array key sends the
          // stored array verbatim (comma elements, non-string
          // elements); only an edited text re-serializes,
          // and dirty elements still survive that edit.
          const textKey = `${k}_text`;
          const stored = formState[k];
          if (!dirtyKeysRef.current.has(textKey)) {
            payload[k] = stored ?? null;
          } else {
            const dirtyEls = Array.isArray(stored)
              ? stored.filter(
                  (el) =>
                    typeof el !== 'string' ||
                    el !== el.trim() ||
                    el.includes(',') ||
                    el === '',
                )
              : typeof stored === 'string'
                ? stored
                    .split(',')
                    .filter((el) => el !== el.trim() || el === '')
                : [];
            payload[k] = [
              ...asStr(formState[textKey])
                .split(',')
                .map((x) => x.trim())
                .filter(Boolean),
              ...dirtyEls,
            ];
          }
        } else if (k === 'telegram_webhook_url') {
          if (dirtyKeysRef.current.has(k)) {
            payload[k] = asStr(formState.telegram_webhook_url).trim();
          }
        } else if (k in CONFIG_NUMERIC_RANGES) {
          // Round-25 (`round25_settings_numeric_omit`): an
          // untouched dirty numeric value is omitted, not
          // parsed -- it must not block saving the tab.
          if (!dirtyKeysRef.current.has(k)) continue;
          const parsed = parseConfigNumeric(k, formState[k]);
          if (parsed === null) {
            throw new ApiRequestError(`${k}: ${t('settings.k002')}`);
          }
          payload[k] = parsed;
        } else {
          payload[k] = formState[k] ?? null;
        }
      }
      if (input.stepUp) {
        payload.__step_up_password = input.stepUp.password;
        if (input.stepUp.code) payload.__step_up_code = input.stepUp.code;
      }
      const ok = unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/save', {
          params: { path: adminPathParams() },
          body: payload,
        }),
      );
      if (keys.includes('secure_path') && typeof formState.secure_path === 'string') {
        const prevPath = getSecurePath();
        const nextPath = formState.secure_path.trim().replace(/^\/+|\/+$/g, '');
        setSecurePath(nextPath);
        // Round-6 V5 (C-M4): the injected window path still points
        // at the old secure_path; every admin API would 404.
        // Reload under the new path.
        if (nextPath && nextPath !== prevPath) {
          const segments = window.location.pathname.split('/');
          const idx = segments.indexOf(prevPath);
          if (idx >= 0) segments[idx] = nextPath;
          else segments.splice(1, 0, nextPath);
          window.location.assign(segments.join('/') + window.location.search);
        }
      }
      return ok;
    },
    onSuccess: (_data, input, ctx) => {
      const snap = (ctx as { snapshot?: Record<string, unknown> } | undefined)?.snapshot;
      for (const k of input.keys) {
        const unchanged = (key: string) =>
          !snap ||
          JSON.stringify(formStateRef.current[key]) === JSON.stringify(snap[key]);
        if (unchanged(k)) dirtyKeysRef.current.delete(k);
        // Round-8 C8-P2-9: _text editor keys map to array keys.
        if (unchanged(`${k}_text`)) dirtyKeysRef.current.delete(`${k}_text`);
      }
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      // Brand follows the site name: refresh the shell brand right after save.
      void queryClient.invalidateQueries({ queryKey: ['admin', 'site-name'] });
      toast.success(t('settings.k001'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('settings.k002'));
    },
  });

  const testMailMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/testSendMail', {
          params: { path: adminPathParams() },
        }),
      ),
    // The endpoint always answers HTTP 200 and carries a real send failure
    // in `data.error` (e.g. "SMTP email_host is not configured"). A bare
    // success toast here used to lie about failed sends — surface the
    // error instead of claiming delivery.
    onSuccess: (data) => {
      const err =
        data !== null && typeof data === 'object' && 'error' in data
          ? (data as { error?: unknown }).error
          : undefined;
      if (typeof err === 'string' && err.trim().length > 0) {
        toast.error(`${t('settings.k004')}：${err}`);
      } else {
        toast.success(t('settings.k003'));
      }
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('settings.k004')),
  });

  // Node communication key (server_token): fetch_config only returns the
  // mask, so reveal/rotate go through dedicated endpoints. The revealed
  // value lives outside formState so saving the server tab never persists
  // it back; the mask in formState means "keep the stored value".
  const [tokenVisible, setTokenVisible] = useState(false);
  const [revealedToken, setRevealedToken] = useState<string | null>(null);
  const [rotateDialogOpen, setRotateDialogOpen] = useState(false);
  const [newToken, setNewToken] = useState<string | null>(null);

  const revealTokenMutation = useMutation({
    mutationFn: async (creds: StepUpCreds) => {
      const data = (await unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/serverToken/reveal', {
          params: { path: adminPathParams() },
          body: creds,
        }),
      )) as ConfigRecord;
      return typeof data.server_token === 'string' ? data.server_token : null;
    },
    onSuccess: (token) => {
      setRevealedToken(token ?? '');
      setTokenVisible(true);
    },
    onError: () => toast.error(t('common.requestFailed')),
  });

  const rotateTokenMutation = useMutation({
    mutationFn: async (creds: StepUpCreds) => {
      const data = (await unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/serverToken/rotate', {
          params: { path: adminPathParams() },
          body: creds,
        }),
      )) as ConfigRecord;
      return typeof data.server_token === 'string' ? data.server_token : null;
    },
    onSuccess: (token) => {
      setRevealedToken(token ?? '');
      setNewToken(token ?? '');
      setTokenVisible(true);
      setRotateDialogOpen(false);
      // Round-8 C8-P2-4: rotation supersedes any unsaved token
      // edit -- clear dirty so a later tab save cannot resurrect
      // the old typed value over the rotated one.
      dirtyKeysRef.current.delete('server_token');
      setFormState((prev) => ({ ...prev, server_token: '••••••••' }));
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
    },
    onError: () => toast.error(t('common.requestFailed')),
  });

  const nodeAuthRequireMachineTokenMutation = useMutation({
    mutationFn: async (input: { enabled: boolean; password: string; code?: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/nodeAuthRequireMachineToken', {
          params: { path: adminPathParams() },
          body: input,
        }),
      ),
    onSuccess: (enabled) => {
      setFetchedNodeAuthRequireMachineToken(Boolean(enabled));
      setField('node_auth_require_machine_token', Boolean(enabled));
      setNodeAuthPassword('');
      setNodeAuthCode('');
      setNodeAuthDialogOpen(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      toast.success(t('settings.k001'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('settings.k002'));
    },
  });

  const copyText = async (text: string) => {
    const ok = await copyTextToClipboard(text);
    if (ok) {
      toast.success(t('settings.k101'));
    } else {
      toast.error(t('settings.k102'));
    }
  };

  const handleCopyToken = async () => {
    if (revealedToken) {
      await copyText(revealedToken);
      return;
    }
    requestStepUp(async (creds) => {
      const token = await revealTokenMutation.mutateAsync(creds);
      if (!token) throw new Error('reveal failed');
      await copyText(token);
    });
  };

  const webhookMutation = useMutation({
    onMutate: () => ({
      url: asStr(formStateRef.current.telegram_webhook_url).trim(),
      token: asStr(formStateRef.current.telegram_bot_token),
    }),
    mutationFn: async (creds: StepUpCreds) => {
      // C7-P1-5: same isSuccess guard as saveConfig -- never
      // persist an unloaded (empty) webhook URL over the stored one.
      if (!configQuery.isSuccess) throw new ApiRequestError(t('common.loadFailed'));
      // Persist the webhook domain first: setTelegramWebhook reads the
      // stored telegram_webhook_url, so an unsaved edit would register
      // the old domain.
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/save', {
          params: { path: adminPathParams() },
          body: {
            telegram_webhook_url: asStr(formState.telegram_webhook_url).trim(),
            // Round-8 C8-P2-4: persist a dirty bot token first too
            // (setTelegramWebhook reads the stored token).
            ...(dirtyKeysRef.current.has('telegram_bot_token')
              ? { telegram_bot_token: asStr(formState.telegram_bot_token).trim() }
              : {}),
            __step_up_password: creds.password,
            ...(creds.code ? { __step_up_code: creds.code } : {}),
          },
        }),
      );
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/setTelegramWebhook', {
          params: { path: adminPathParams() },
          body: {
            telegram_bot_token: asStr(formState.telegram_bot_token) || null,
            password: creds.password,
            code: creds.code ?? null,
          },
        }),
      );
    },
    onSuccess: (data, _creds, savedSnapshot) => {
      // Round-9 C9-P2-5: only clear dirty for values unchanged
      // since the save started; in-flight edits stay dirty.
      const snap = savedSnapshot as { url?: string; token?: string } | undefined;
      if (snap && asStr(formStateRef.current.telegram_webhook_url).trim() === snap.url) {
        dirtyKeysRef.current.delete('telegram_webhook_url');
      }
      if (snap && asStr(formStateRef.current.telegram_bot_token) === snap.token) {
        dirtyKeysRef.current.delete('telegram_bot_token');
      }
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      // The webhook itself is set; only the command-menu registration
      // can fail — warn instead of claiming full success.
      if (data && data.commands_registered === false) {
        toast.warning(t('settings.k174'));
      } else {
        toast.success(t('settings.k005'));
      }
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('settings.k006')),
  });

  const requestStepUp = (action: (creds: StepUpCreds) => Promise<void>) => {
    if (configWriting.current || stepUpActionRef.current || nodeAuthPendingRef.current) return;
    stepUpActionRef.current = action;
    setStepUpPassword('');
    setStepUpCode('');
    setStepUpAction(() => action);
  };
  const closeStepUp = () => {
    stepUpActionRef.current = null;
    setStepUpAction(null);
    setStepUpPassword('');
    setStepUpCode('');
  };
  const confirmStepUp = () => runConfigWrite(async () => {
    const action = stepUpActionRef.current;
    if (!action || !stepUpPassword) return;
    setStepUpPending(true);
    try {
      await action({
        password: stepUpPassword,
        code: stepUpCode.trim() || undefined,
      });
      closeStepUp();
    } catch {
      // The underlying mutation already toasted; keep the dialog
      // open so a wrong password/code can be corrected.
    } finally {
      setStepUpPending(false);
    }
  });
  // Save wrapper: prompt step-up only when a sensitive key was
  // actually edited (dirty), mirroring the backend change check.
  const saveConfig = async (keys: string[], preset?: StepUpCreds) => {
    if (!preset && (configWriting.current || stepUpActionRef.current || nodeAuthPendingRef.current)) return;
    // Round-6 V5 (C-M2): never save before config loaded --
    // formState would send null/empty/false over real values.
    if (!configQuery.isSuccess) {
      toast.error(t('common.loadFailed'));
      return;
    }
    const needsStepUp =
      !preset &&
      keys.some((k) => SENSITIVE_CONFIG_KEYS.has(k) && dirtyKeysRef.current.has(k));
    if (!needsStepUp) {
      try {
        if (preset) await saveConfigMutation.mutateAsync({ keys, stepUp: preset });
        else await runConfigWrite(() => saveConfigMutation.mutateAsync({ keys }));
      } catch (err) {
        // Fire-and-forget tab saves already toasted via onError;
        // preset-credential callers (node-auth flow) need the
        // failure to stop their second step.
        if (preset) throw err;
      }
      return;
    }
    requestStepUp(async (creds) => {
      await saveConfigMutation.mutateAsync({ keys, stepUp: creds });
    });
  };

  const saveMailTplMutation = useMutation({
    onMutate: () => ({ ...mailTplRef.current }),
    mutationFn: async () => {
      // C7-P1-3: never save before the template detail loaded.
      if (!mailTemplateDetailQuery.isSuccess) {
        throw new ApiRequestError(t('common.loadFailed'));
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/mail/template/save', {
          params: { path: adminPathParams() },
          body: {
            name: selectedMailTpl,
            subject: mailSubject,
            content: mailContent,
          },
        }),
      );
    },
    onSuccess: (_data, _vars, snap) => {
      // Round-14 C14-P2-5: only clear dirty if the editor still
      // shows exactly what was saved.
      const cur = mailTplRef.current;
      if (
        snap &&
        cur.name === snap.name &&
        cur.subject === snap.subject &&
        cur.content === snap.content
      ) {
        mailTplDirtyRef.current = false;
      }
      void queryClient.invalidateQueries({ queryKey: ['admin', 'mail-templates'] });
      void queryClient.invalidateQueries({ queryKey: ['admin', 'mail-template', selectedMailTpl] });
      toast.success(t('settings.k007'));
    },
  });

  const redisCacheQuery = useQuery({
    queryKey: ['admin', 'redis-cache'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/redisCache', {
          params: { path: adminPathParams() },
        }),
      ),
    refetchInterval: pollingInterval(15_000),
  });

  const toggleRedisCacheMutation = useMutation({
    mutationFn: async (payload: { enabled: boolean; cluster?: boolean }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/system/redisCache', {
          params: { path: adminPathParams() },
          body: payload,
        }),
      ),
    onSuccess: (status) => {
      queryClient.setQueryData(['admin', 'redis-cache'], status);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      toast.success(status.message);
    },
    onError: (err) => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'redis-cache'] });
      toast.error(
        err instanceof ApiRequestError ? err.message : t('settings.k008'),
      );
    },
  });

  const resetMailTplMutation = useMutation({
    // C16-P2-7 (`round16_mail_reset_snapshot`): vars snapshot
    // the editor at reset start; success clears dirty only if
    // nothing was edited while resetting.
    mutationFn: async (vars: { name: string; subject: string; content: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/mail/template/reset', {
          params: { path: adminPathParams() },
          body: { name: vars.name },
        }),
      ),
    onSuccess: (_data, vars) => {
      const cur = mailTplRef.current;
      if (
        cur.name === vars.name &&
        cur.subject === vars.subject &&
        cur.content === vars.content
      ) {
        mailTplDirtyRef.current = false;
      }
      void queryClient.invalidateQueries({ queryKey: ['admin', 'mail-template', vars.name] });
      toast.success(t('settings.k009'));
    },
  });

  // C15-P2-2 (`round15_mail_tpl_mutex`): save/reset one group.
  const mailTplMutex = useActionMutex();
  const mailTplPending = useMutexPendingList(mailTplMutex, 'mail-tpl', [
    saveMailTplMutation.isPending,
    resetMailTplMutation.isPending,
  ]);
  const settingsPending = saveConfigMutation.isPending || testMailMutation.isPending ||
    toggleRedisCacheMutation.isPending || revealTokenMutation.isPending ||
    rotateTokenMutation.isPending || webhookMutation.isPending ||
    nodeAuthRequireMachineTokenMutation.isPending || nodeAuthPending || stepUpPending;

  const nodeAuthRequireMachineToken = asBool(formState.node_auth_require_machine_token);
  const nodeAuthRequireMachineTokenChanged =
    fetchedNodeAuthRequireMachineToken !== null &&
    nodeAuthRequireMachineToken !== fetchedNodeAuthRequireMachineToken;

  const saveServerConfig = async (preset?: StepUpCreds) => {
    await saveConfig([
      'server_token',
      'server_pull_interval',
      'server_push_interval',
      'server_ws_enable',
      'server_ws_url',
      'fast_cutoff_enable',
      'real_ip_resolve_enable',
    ], preset);
  };

  const handleSaveServerConfig = () => {
    if (configWriting.current || stepUpActionRef.current || nodeAuthPendingRef.current) return;
    if (nodeAuthRequireMachineTokenChanged) {
      setNodeAuthPassword('');
      setNodeAuthDialogOpen(true);
      return;
    }
    void saveServerConfig().catch(() => undefined);
  };

  const confirmNodeAuthRequireMachineToken = async () => {
    if (nodeAuthPendingRef.current || configWriting.current || !nodeAuthPassword) return;
    nodeAuthPendingRef.current = true;
    setNodeAuthPending(true);
    try {
      // Save the ordinary node-communication keys first; the protected
      // switch flips only after the password check succeeds.
      const creds: StepUpCreds = {
        password: nodeAuthPassword,
        code: nodeAuthCode.trim() || undefined,
      };
      await runConfigWrite(async () => {
        await saveServerConfig(creds);
        await nodeAuthRequireMachineTokenMutation.mutateAsync({
          enabled: nodeAuthRequireMachineToken,
          password: creds.password,
          code: creds.code,
        });
      });
    } catch {
      // Both mutations surface their own error toast; keep the dialog
      // open so a wrong password can be corrected.
    } finally {
      nodeAuthPendingRef.current = false;
      setNodeAuthPending(false);
    }
  };

  // Round-25 form5: dirty bool/numeric stored values are
  // listed loudly instead of only showing fallback.
  // Round-26 C26-P2-1 form5: list also covers select
  // values outside their options, non-string values on
  // string keys, and dirty array elements.
  // Round-28 C28-P2-1 (`round28_settings_dirty_list_shape`):
  // the list is modelled on the backend fetch shape --
  // bool keys display boolean (stop_register/force_https
  // display i64 0/1), numeric keys display i64, the rest
  // string. Non-rendered numeric/bool keys are typed too
  // (they used to fall into the string fallback and list
  // 15 false positives on a default config). Dirty raw
  // shapes normalization hides arrive as key names in
  // `_dirty_raw_keys` from the backend.
  const dirtyConfigList = (() => {
    const { entries } = settingsDirtyConfig(
      formState,
      (configQuery.data as Record<string, unknown> | undefined)?._dirty_raw_keys,
      plansQuery.isSuccess
          ? (plansQuery.data ?? []).map((p) => p.id)
          : plansQuery.isError
            ? [] // round30_try_out_plans_error: unknown != valid
            : null,
    );
    const out: string[] = [];
    for (const [k, entry] of entries) {
      // Editing-in-progress is not stored dirt.
      // Round-30 C30-P2-2 (`round30_dirty_text_alias`).
      if (dirtyKeysRef.current.has(k) || dirtyKeysRef.current.has(`${k}_text`))
        continue;
      out.push(
        SETTINGS_NON_RENDERED_KEYS.has(k) || !(k in formState)
          ? `${entry}${t('settings.k238')}`
          : entry,
      );
    }
    return out;
  })();

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('settings.k010')}</h1>
        <p className="text-xs text-secondary">
          {t('settings.k096')}
        </p>
      </div>
      {dirtyConfigList.length > 0 && (
        <p className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm text-amber-700 dark:text-amber-300">
          {t('settings.k236', { v0: dirtyConfigList.join(', ') })}
        </p>
      )}
      {!configQuery.isSuccess ? (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-surface p-4">
          <p className="text-sm text-secondary">
            {configQuery.isError ? t('common.loadFailed') : t('common.loading')}
          </p>
          {configQuery.isError ? (
            <Button type="button" onClick={() => void configQuery.refetch()}>
              {t('common.refresh')}
            </Button>
          ) : null}
        </div>
      ) : null}

      {redisCacheQuery.isError && <LoadError query={redisCacheQuery} compact />}

      {/* Optional Redis Cache Live Toggle */}
      <div className="flex flex-wrap items-center justify-between gap-4 rounded-xl border border-border bg-surface px-5 py-4">
        <div className="flex items-start gap-3">
          <div className="mt-0.5 rounded-lg bg-brand-soft p-2 text-brand">
            <Database className="h-4 w-4" />
          </div>
          <div className="space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-sm font-semibold text-foreground">{t('settings.k011')}</span>
              <span
                className={
                  redisCacheQuery.data?.state === 'active'
                    ? 'inline-flex items-center rounded-full bg-emerald-500/15 px-2.5 py-0.5 text-xs font-medium text-emerald-600 dark:text-emerald-400'
                    : redisCacheQuery.data?.state === 'fallback'
                      ? 'inline-flex items-center rounded-full bg-amber-500/15 px-2.5 py-0.5 text-xs font-medium text-amber-600 dark:text-amber-400'
                      : 'inline-flex items-center rounded-full bg-subtle px-2.5 py-0.5 text-xs font-medium text-secondary'
                }
              >
                {toggleRedisCacheMutation.isPending
                  ? t('settings.k012')
                  : (redisCacheQuery.data?.message ?? (redisCacheQuery.isError ? t('common.loadFailed') : t('settings.k013')))}
              </span>
            </div>
            {redisCacheQuery.data && <p className="text-xs text-secondary">
              {redisCacheQuery.data.state === 'fallback' && redisCacheQuery.data.last_error
                ? t('settings.k093', { v0: redisCacheQuery.data.last_error })
                : t('settings.k094', { v0: redisCacheQuery.data?.cluster ? 'REDIS_NODES' : 'REDIS_URL' })}
            </p>}
          </div>
        </div>
        <Switch
          aria-label={t('settings.k011')}
          checked={Boolean(redisCacheQuery.data?.enabled)}
          disabled={settingsPending || !redisCacheQuery.isSuccess}
          onCheckedChange={(checked) => void runConfigWrite(() => toggleRedisCacheMutation.mutateAsync({ enabled: checked }))}
        />
      </div>

      {/* Standalone vs Redis Cluster live switch */}
      <div className="flex flex-wrap items-center justify-between gap-4 rounded-xl border border-border bg-surface px-5 py-4">
        <div className="flex items-start gap-3">
          <div className="mt-0.5 rounded-lg bg-brand-soft p-2 text-brand">
            <Database className="h-4 w-4" />
          </div>
          <div className="space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-sm font-semibold text-foreground">{t('settings.k014')}</span>
              <span className="inline-flex items-center rounded-full bg-subtle px-2.5 py-0.5 text-xs font-medium text-secondary">
                {redisCacheQuery.data
                  ? (redisCacheQuery.data.cluster ? t('settings.k015') : t('settings.k016'))
                  : (redisCacheQuery.isError ? t('common.loadFailed') : t('common.loading'))}
              </span>
            </div>
            {redisCacheQuery.data && <p className="text-xs text-secondary">
              {redisCacheQuery.data?.cluster_configured
                ? t('settings.k017')
                : t('settings.k018')}
            </p>}
          </div>
        </div>
        <Switch
          aria-label={t('settings.k014')}
          checked={Boolean(redisCacheQuery.data?.cluster)}
          disabled={
            settingsPending ||
            !redisCacheQuery.isSuccess ||
            !redisCacheQuery.data?.cluster_configured
          }
          onCheckedChange={(checked) => void runConfigWrite(() =>
            toggleRedisCacheMutation.mutateAsync({
              enabled: Boolean(redisCacheQuery.data?.enabled),
              cluster: checked,
            }))}
        />
      </div>

      <Tabs
        defaultValue="site"
        className="space-y-5"
      >
        <TabsList>
          <TabsTrigger value="site">{t('settings.k019')}</TabsTrigger>
          <TabsTrigger value="safe">{t('settings.k020')}</TabsTrigger>
          <TabsTrigger value="email">{t('settings.k021')}</TabsTrigger>
          <TabsTrigger value="subscribe">{t('settings.k022')}</TabsTrigger>
          <TabsTrigger value="server">{t('settings.k023')}</TabsTrigger>
          <TabsTrigger value="invite">{t('orders.k019')}</TabsTrigger>
          <TabsTrigger value="telegram">{t('settings.k024')}</TabsTrigger>
        </TabsList>

        {/* 1. Site */}
        <TabsContent value="site" className="rounded-xl border border-border bg-surface p-6 space-y-5">
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-app_name`}>{t('settings.k025')}</Label>
              <Input id={`${fieldId}-app_name`}
                value={asStr(formState.app_name)}
                onChange={(e) => setField('app_name', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-app_url`}>{t('settings.k026')}</Label>
              <Input id={`${fieldId}-app_url`}
                placeholder="https://panel.example.com"
                value={asStr(formState.app_url)}
                onChange={(e) => setField('app_url', e.target.value)}
              />
              {/* R2-L7: the backend already returns `app_url` with the
                  settings fetch, so no new endpoint is needed — warn
                  in place when it is empty. Checkout fails closed
                  without it unless users reach the panel over https
                  through a trusted reverse proxy (the boot log warns
                  too, but an admin may never read it). Gated on the
                  settings having loaded so the hint does not flash
                  while the form is still empty. */}
              {configQuery.data != null &&
                asStr(formState.app_url).trim() === '' && (
                  <p className="text-xs font-medium text-amber-600 dark:text-amber-400">
                    {t('settings.k147')}
                  </p>
                )}
              <p className="text-xs text-muted-foreground">{t('settings.k186')}</p>
            </div>
            <div className="space-y-1.5 sm:col-span-2">
              <Label htmlFor={`${fieldId}-app_description`}>{t('settings.k027')}</Label>
              <Input id={`${fieldId}-app_description`}
                value={asStr(formState.app_description)}
                onChange={(e) => setField('app_description', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-frontend_background_url`}>{t('settings.k109')}</Label>
              {/* Login-page background (PC): a plain image link (admin's
                  own image host). Empty = fall back to the mobile URL;
                  both empty = no photo, only the gradient. Saved with
                  the site tab like any other URL field. */}
              <Input id={`${fieldId}-frontend_background_url`}
                placeholder="https://example.com/background.jpg"
                value={asStr(formState.frontend_background_url)}
                onChange={(e) => setField('frontend_background_url', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-frontend_background_url_mobile`}>{t('settings.k150')}</Label>
              {/* Login-page background (mobile): same rule as the PC
                  one. Empty = fall back to the PC URL. The login page
                  auto-detects the device (900px breakpoint) and applies
                  the matching photo. */}
              <Input id={`${fieldId}-frontend_background_url_mobile`}
                placeholder="https://example.com/background-mobile.jpg"
                value={asStr(formState.frontend_background_url_mobile)}
                onChange={(e) => setField('frontend_background_url_mobile', e.target.value)}
              />
            </div>
            <div className="space-y-1.5 sm:col-span-2">
              <Label htmlFor={`${fieldId}-logo`}>{t('settings.k134')}</Label>
              {/* Site logo: a plain image link (admin's own image host).
                  Shown on the user login page and the admin sidebar brand.
                  Empty = no logo anywhere, only the site name text. */}
              <Input id={`${fieldId}-logo`}
                placeholder="https://example.com/logo.png"
                value={asStr(formState.logo)}
                onChange={(e) => setField('logo', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-subscribe_url`}>{t('settings.k028')}</Label>
              <Input id={`${fieldId}-subscribe_url`}
                placeholder="https://sub.example.com"
                value={asStr(formState.subscribe_url)}
                onChange={(e) => setField('subscribe_url', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-tos_url`}>{t('settings.k029')}</Label>
              <Input id={`${fieldId}-tos_url`}
                value={asStr(formState.tos_url)}
                onChange={(e) => setField('tos_url', e.target.value)}
              />
            </div>
            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-currency`}>{t('settings.k030')}</Label>
                <Input id={`${fieldId}-currency`}
                  value={asStr(formState.currency, 'CNY')}
                  onChange={(e) => setField('currency', e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-currency_symbol`}>{t('settings.k031')}</Label>
                <Input id={`${fieldId}-currency_symbol`}
                  value={asStr(formState.currency_symbol, '¥')}
                  onChange={(e) => setField('currency_symbol', e.target.value)}
                />
              </div>
            </div>
            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-try_out_plan_id`}>{t('settings.k032')}</Label>
                <Select id={`${fieldId}-try_out_plan_id`}
                  value={asStr(formState.try_out_plan_id, '0')}
                  onChange={(e) => setField('try_out_plan_id', Number(e.target.value))}
                >
                  <option value="0">{t('settings.k033')}</option>
                  {(plansQuery.data ?? []).map((p) => (
                    <option key={p.id} value={String(p.id)}>
                      {p.name}
                    </option>
                  ))}
                </Select>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-try_out_hour`}>{t('settings.k034')}</Label>
                <Input id={`${fieldId}-try_out_hour`}
                  type="number"
                  value={asStr(formState.try_out_hour, '1')}
                  onChange={(e) => setField('try_out_hour', e.target.value)}
                />
              </div>
            </div>
            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-ticket_image_retention_days`}>{t('settings.k110')}</Label>
                <Input id={`${fieldId}-ticket_image_retention_days`}
                  type="number"
                  min={0}
                  max={3650}
                  value={asStr(formState.ticket_image_retention_days, '180')}
                  onChange={(e) => setField('ticket_image_retention_days', e.target.value)}
                />
              </div>
            </div>
          </div>

          <div className="flex flex-wrap gap-6 border-t border-border pt-4">
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.stop_register)}
                onCheckedChange={(v) => setField('stop_register', v ? 1 : 0)}
              />
              <span>{t('settings.k035')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.force_https)}
                onCheckedChange={(v) => setField('force_https', v ? 1 : 0)}
              />
              <span>{t('settings.k036')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.ticket_must_wait_reply)}
                onCheckedChange={(v) => setField('ticket_must_wait_reply', v)}
              />
              <span>{t('settings.k037')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.ticket_image_upload_enable, true)}
                onCheckedChange={(v) => setField('ticket_image_upload_enable', v)}
              />
              <span>{t('settings.k097')}</span>
            </label>
          </div>

          <div className="flex justify-end">
            <Button
              type="button"
              disabled={settingsPending}
              onClick={() => {
                // R3-L9: refuse to save a malformed site URL in place.
                if (!isValidAppUrl(formState.app_url)) {
                  toast.error(t('settings.k148'));
                  return;
                }
                saveConfig([
                  'app_name',
                  'app_url',
                  'app_description',
                  'frontend_background_url',
                  'frontend_background_url_mobile',
                  'logo',
                  'subscribe_url',
                  'tos_url',
                  'currency',
                  'currency_symbol',
                  'try_out_plan_id',
                  'try_out_hour',
                  'stop_register',
                  'force_https',
                  'ticket_must_wait_reply',
                  'ticket_image_upload_enable',
                  'ticket_image_retention_days',
                ]);
              }}
            >
              <Save className="h-4 w-4" />
              <span>{t('settings.k038')}</span>
            </Button>
          </div>
        </TabsContent>

        {/* 2. Security & Captcha */}
        <TabsContent value="safe" className="rounded-xl border border-border bg-surface p-6 space-y-5">
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-secure_path`}>{t('settings.k039')}</Label>
              <Input id={`${fieldId}-secure_path`}
                className="font-mono"
                value={asStr(formState.secure_path, 'admin')}
                onChange={(e) => setField('secure_path', e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-admin_session_ttl_hours`}>{t('settings.k224')}</Label>
              <Input id={`${fieldId}-admin_session_ttl_hours`} type="number" min={1} max={168}
                value={asStr(formState.admin_session_ttl_hours, '24')}
                onChange={(e) => setField('admin_session_ttl_hours', e.target.value)} />
              <p className="text-xs text-muted">{t('settings.k225')}</p>
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-admin_session_idle_minutes`}>{t('settings.k226')}</Label>
              <Input id={`${fieldId}-admin_session_idle_minutes`} type="number" min={5} max={1440}
                value={asStr(formState.admin_session_idle_minutes, '120')}
                onChange={(e) => setField('admin_session_idle_minutes', e.target.value)} />
              <p className="text-xs text-muted">{t('settings.k227')}</p>
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-captcha_type`}>{t('settings.k040')}</Label>
              <Select id={`${fieldId}-captcha_type`}
                value={asStr(formState.captcha_type, 'turnstile')}
                onChange={(e) => setField('captcha_type', e.target.value)}
              >
                <option value="turnstile">Cloudflare Turnstile</option>
                <option value="recaptcha">Google reCAPTCHA v2</option>
                <option value="recaptcha-v3">Google reCAPTCHA v3</option>
              </Select>
            </div>

            <div className="space-y-1.5 sm:col-span-2">
              <Label htmlFor={`${fieldId}-email_whitelist_suffix_text`}>{t('settings.k041')}</Label>
              <Input id={`${fieldId}-email_whitelist_suffix_text`}
                value={asStr(formState.email_whitelist_suffix_text)}
                onChange={(e) => setField('email_whitelist_suffix_text', e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-turnstile_site_key`}>Turnstile Site Key</Label>
              <Input id={`${fieldId}-turnstile_site_key`}
                className="font-mono text-xs"
                value={asStr(formState.turnstile_site_key)}
                onChange={(e) => setField('turnstile_site_key', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-turnstile_secret_key`}>Turnstile Secret Key</Label>
              <Input id={`${fieldId}-turnstile_secret_key`}
                type="password"
                className="font-mono text-xs"
                value={asStr(formState.turnstile_secret_key)}
                onChange={(e) => setField('turnstile_secret_key', e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-recaptcha_site_key`}>reCAPTCHA Site Key</Label>
              <Input id={`${fieldId}-recaptcha_site_key`}
                className="font-mono text-xs"
                value={asStr(formState.recaptcha_site_key)}
                onChange={(e) => setField('recaptcha_site_key', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-recaptcha_key`}>reCAPTCHA Secret Key</Label>
              <Input id={`${fieldId}-recaptcha_key`}
                type="password"
                className="font-mono text-xs"
                value={asStr(formState.recaptcha_key)}
                onChange={(e) => setField('recaptcha_key', e.target.value)}
              />
            </div>
          </div>

          <div className="flex flex-wrap gap-6 border-t border-border pt-4">
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.email_verify)}
                onCheckedChange={(v) => setField('email_verify', v)}
              />
              <span>{t('settings.k042')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.login_with_mail_link_enable)}
                onCheckedChange={(v) => setField('login_with_mail_link_enable', v)}
              />
              <span>{t('settings.k175')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.safe_mode_enable)}
                onCheckedChange={(v) => setField('safe_mode_enable', v)}
              />
              <span>{t('settings.k228')}</span>
            </label>
            {asBool(formState.safe_mode_enable) && asStr(formState.app_url).trim() === '' && (
              <p className="text-xs font-medium text-amber-600 dark:text-amber-400 sm:col-span-2">{t('settings.k229')}</p>
            )}
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.email_whitelist_enable)}
                onCheckedChange={(v) => setField('email_whitelist_enable', v)}
              />
              <span>{t('settings.k043')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.captcha_enable)}
                onCheckedChange={(v) => setField('captcha_enable', v)}
              />
              <span>{t('settings.k044')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.admin_captcha_enable)}
                onCheckedChange={(v) => {
                  setField('admin_captcha_enable', v);
                  // P3-L4: touched only when the new value differs
                  // from the fetched effective value — toggling twice
                  // (back to fetched) un-touches it.
                  setAdminCaptchaTouched(
                    fetchedAdminCaptcha === null ? true : v !== fetchedAdminCaptcha,
                  );
                }}
              />
              <span>{t('settings.k149')}</span>
              {!asBool(formState.admin_captcha_enable_explicit, false) && (
                <span className="text-muted">({t('settings.k151')})</span>
              )}
            </label>
          </div>

          {/* IP registration limit (original Xboard: register_limit_by_ip_enable/count/expire) */}
          <div className="space-y-3 border-t border-border pt-4">
            <div className="space-y-1">
              <h3 className="text-sm font-semibold">{t('settings.k152')}</h3>
              <p className="text-xs text-muted">{t('settings.k153')}</p>
            </div>
            <Switch
              aria-label={t('settings.k152')}
              checked={asBool(formState.register_limit_by_ip_enable, true)}
              onCheckedChange={(v) => setField('register_limit_by_ip_enable', v)}
            />
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-register_limit_count`}>{t('settings.k154')}</Label>
                <Input id={`${fieldId}-register_limit_count`}
                  type="number"
                  min={1}
                  value={asStr(formState.register_limit_count, '3')}
                  onChange={(e) => setField('register_limit_count', e.target.value)}
                />
                <p className="text-xs text-muted">{t('settings.k155')}</p>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-register_limit_expire`}>{t('settings.k156')}</Label>
                <Input id={`${fieldId}-register_limit_expire`}
                  type="number"
                  min={1}
                  value={asStr(formState.register_limit_expire, '60')}
                  onChange={(e) => setField('register_limit_expire', e.target.value)}
                />
                <p className="text-xs text-muted">{t('settings.k157')}</p>
              </div>
            </div>
          </div>

          {/* Password attempt limit (original Xboard: password_limit_enable/count/expire) */}
          <div className="space-y-3 border-t border-border pt-4">
            <div className="space-y-1">
              <h3 className="text-sm font-semibold">{t('settings.k158')}</h3>
              <p className="text-xs text-muted">{t('settings.k159')}</p>
            </div>
            <Switch
              aria-label={t('settings.k158')}
              checked={asBool(formState.password_limit_enable, true)}
              onCheckedChange={(v) => setField('password_limit_enable', v)}
            />
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-password_limit_count`}>{t('settings.k160')}</Label>
                <Input id={`${fieldId}-password_limit_count`}
                  type="number"
                  min={1}
                  value={asStr(formState.password_limit_count, '5')}
                  onChange={(e) => setField('password_limit_count', e.target.value)}
                />
                <p className="text-xs text-muted">{t('settings.k161')}</p>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-password_limit_expire`}>{t('settings.k162')}</Label>
                <Input id={`${fieldId}-password_limit_expire`}
                  type="number"
                  min={1}
                  value={asStr(formState.password_limit_expire, '60')}
                  onChange={(e) => setField('password_limit_expire', e.target.value)}
                />
                <p className="text-xs text-muted">{t('settings.k163')}</p>
              </div>
            </div>
          </div>

          <TwoFactorSection />

          <div className="flex justify-end">
            <Button
              type="button"
              disabled={settingsPending}
              onClick={() =>
                saveConfig([
                  'secure_path',
                  'admin_session_ttl_hours',
                  'admin_session_idle_minutes',
                  'safe_mode_enable',
                  'email_verify',
                  'login_with_mail_link_enable',
                  'email_whitelist_enable',
                  'email_whitelist_suffix',
                  'captcha_enable',
                  // M1: only send the admin switch when the operator
                  // touched it — the fetched value is the effective
                  // (possibly inherited) one, and echoing it back would
                  // persist it as an explicit row, killing follow-mode.
                  ...(adminCaptchaTouched ? ['admin_captcha_enable'] : []),
                  'captcha_type',
                  'turnstile_site_key',
                  'turnstile_secret_key',
                  'recaptcha_site_key',
                  'recaptcha_key',
                  'password_limit_enable',
                  'password_limit_count',
                  'password_limit_expire',
                  'register_limit_by_ip_enable',
                  'register_limit_count',
                  'register_limit_expire',
                ])
              }
            >
              <Save className="h-4 w-4" />
              <span>{t('settings.k046')}</span>
            </Button>
          </div>
        </TabsContent>

        {/* 3. Email & Templates */}
        <TabsContent value="email" className="space-y-5">
          <div className="rounded-xl border border-border bg-surface p-6 space-y-5">
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-email_host`}>{t('settings.k047')}</Label>
                <Input id={`${fieldId}-email_host`}
                  placeholder="smtp.resend.com"
                  value={asStr(formState.email_host)}
                  onChange={(e) => setField('email_host', e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-email_port`}>{t('settings.k048')}</Label>
                <Input id={`${fieldId}-email_port`}
                  placeholder="465 / 587"
                  value={asStr(formState.email_port)}
                  onChange={(e) => setField('email_port', e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-email_encryption`}>{t('settings.k049')}</Label>
                <Select id={`${fieldId}-email_encryption`}
                  value={asStr(formState.email_encryption, 'tls')}
                  onChange={(e) => setField('email_encryption', e.target.value)}
                >
                  <option value="tls">STARTTLS / TLS</option>
                  <option value="ssl">Implicit SSL (465)</option>
                  <option value="">{t('settings.k050')}</option>
                </Select>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-email_username`}>{t('settings.k051')}</Label>
                <Input id={`${fieldId}-email_username`}
                  value={asStr(formState.email_username)}
                  onChange={(e) => setField('email_username', e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-email_password`}>{t('settings.k052')}</Label>
                <Input id={`${fieldId}-email_password`}
                  type="password"
                  value={asStr(formState.email_password)}
                  onChange={(e) => setField('email_password', e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-email_from_address`}>{t('settings.k053')}</Label>
                <Input id={`${fieldId}-email_from_address`}
                  placeholder="noreply@example.com"
                  value={asStr(formState.email_from_address)}
                  onChange={(e) => setField('email_from_address', e.target.value)}
                />
              </div>
            </div>

            <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border pt-4">
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch
                  checked={asBool(formState.remind_mail_enable)}
                  onCheckedChange={(v) => setField('remind_mail_enable', v)}
                />
                <span>{t('settings.k054')}</span>
              </label>

              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="button"
                  variant="outline"
                  disabled={settingsPending}
                  onClick={() => void runConfigWrite(() => testMailMutation.mutateAsync())}
                >
                  <Mail className="h-4 w-4" />
                  <span>{t('settings.k055')}</span>
                </Button>
                <Button
                  type="button"
                  disabled={settingsPending}
                  onClick={() =>
                    saveConfig([
                      'email_host',
                      'email_port',
                      'email_encryption',
                      'email_username',
                      'email_password',
                      'email_from_address',
                      'remind_mail_enable',
                    ])
                  }
                >
                  <Save className="h-4 w-4" />
                  <span>{t('settings.k056')}</span>
                </Button>
              </div>
            </div>
          </div>

          {/* Mail Template Editor */}
          <div className="rounded-xl border border-border bg-surface p-6 space-y-4">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div>
                <h3 className="text-sm font-semibold text-foreground">{t('settings.k057')}</h3>
                <p className="text-xs text-secondary">
                  {t('settings.k095')}
                </p>
              </div>
              <Select
                className="w-48"
                aria-label={t('settings.k057')}
                value={selectedMailTpl}
                disabled={mailTplPending || !mailTemplatesQuery.isSuccess}
                onChange={(e) => {
                  if (mailWriting.current || mailTplMutex.pendingRef.current) return;
                  // Round-6 V5 (C-M5): clear synchronously so the
                  // previous template's content can never be saved
                  // over the newly selected one.
                  mailTplDirtyRef.current = false;
                  setMailSubject('');
                  setMailContent('');
                  setSelectedMailTpl(e.target.value);
                }}
              >
                {!mailTemplatesQuery.data?.some((tpl) => tpl.name === selectedMailTpl) && (
                  <option value={selectedMailTpl}>{selectedMailTpl}</option>
                )}
                {(mailTemplatesQuery.data ?? []).map((tpl) => (
                  <option key={tpl.name} value={tpl.name}>
                    {tpl.label} ({tpl.name})
                  </option>
                ))}
              </Select>
            </div>

            {mailTemplatesQuery.isError && <LoadError query={mailTemplatesQuery} compact />}
            {mailTemplatesQuery.isPending && <p className="text-xs text-muted">{t('common.loading')}</p>}
            {mailTemplatesQuery.isSuccess && mailTemplatesQuery.data.length === 0 && (
              <p className="text-xs text-muted">{t('common.noRecords')}</p>
            )}

            {mailTemplateDetailQuery.isError ? (
              <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-surface p-4">
                <p className="text-xs text-muted">{t('common.loadFailed')}</p>
                <Button type="button" onClick={() => void mailTemplateDetailQuery.refetch()}>
                  {t('common.refresh')}
                </Button>
              </div>
            ) : null}
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-subject`}>{t('settings.k058')}</Label>
              <Input id={`${fieldId}-subject`} value={mailSubject} disabled={mailTplPending || !mailTemplateDetailQuery.isSuccess} onChange={(e) => { mailTplDirtyRef.current = true; setMailSubject(e.target.value); }} />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-body`}>{t('settings.k059')}</Label>
              <Textarea
                id={`${fieldId}-body`}
                rows={6}
                className="font-mono text-xs"
                disabled={mailTplPending || !mailTemplateDetailQuery.isSuccess}
                value={mailContent}
                onChange={(e) => { mailTplDirtyRef.current = true; setMailContent(e.target.value); }}
              />
            </div>

            <div className="flex justify-end gap-2">
              <Button
                type="button"
                variant="outline"
                disabled={mailTplPending || !mailTemplateDetailQuery.isSuccess}
                size="sm"
                onClick={() => void runMailWrite(() => resetMailTplMutation.mutateAsync({ ...mailTplRef.current }))}
              >
                <RotateCcw className="h-3.5 w-3.5" />
                <span>{t('settings.k060')}</span>
              </Button>
              <Button
                type="button"
                disabled={mailTplPending || !mailTemplateDetailQuery.isSuccess}
                size="sm"
                onClick={() => void runMailWrite(() => saveMailTplMutation.mutateAsync())}
              >
                <Save className="h-3.5 w-3.5" />
                <span>{t('settings.k061')}</span>
              </Button>
            </div>
          </div>
        </TabsContent>

        {/* 4. Subscribe & Templates */}
        <TabsContent
          value="subscribe"
          className="rounded-xl border border-border bg-surface p-6 space-y-5"
        >
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-subscribe_path`}>{t('settings.k062')}</Label>
              <Input id={`${fieldId}-subscribe_path`}
                className="font-mono"
                value={asStr(formState.subscribe_path, 's')}
                onChange={(e) => setField('subscribe_path', e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-reset_traffic_method`}>{t('settings.k063')}</Label>
              <Select id={`${fieldId}-reset_traffic_method`}
                value={asStr(formState.reset_traffic_method, '0')}
                onChange={(e) => setField('reset_traffic_method', Number(e.target.value))}
              >
                <option value="0">{t('plans.k027')}</option>
                <option value="1">{t('settings.k064')}</option>
                <option value="2">{t('settings.k065')}</option>
                <option value="3">{t('plans.k030')}</option>
                <option value="4">{t('settings.k066')}</option>
                <option value="5">{t('settings.k239')}</option>
              </Select>
            </div>
          </div>

          <div className="flex flex-wrap gap-6">
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.plan_change_enable, true)}
                onCheckedChange={(v) => setField('plan_change_enable', v)}
              />
              <span>{t('settings.k067')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.surplus_enable, true)}
                onCheckedChange={(v) => setField('surplus_enable', v)}
              />
              <span>{t('settings.k068')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.show_info_to_server_enable)}
                onCheckedChange={(v) => setField('show_info_to_server_enable', v)}
              />
              <span>{t('settings.k069')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.show_protocol_to_server_enable)}
                onCheckedChange={(v) => setField('show_protocol_to_server_enable', v)}
              />
              <span>{t('settings.k070')}</span>
            </label>
          </div>

          <div className="grid grid-cols-1 gap-4 border-t border-border pt-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-subscribe_template_clashmeta`}>{t('settings.k071')}</Label>
              <Textarea id={`${fieldId}-subscribe_template_clashmeta`}
                rows={6}
                className="font-mono text-xs"
                value={asStr(formState.subscribe_template_clashmeta)}
                onChange={(e) => setField('subscribe_template_clashmeta', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-subscribe_template_singbox`}>{t('settings.k072')}</Label>
              <Textarea id={`${fieldId}-subscribe_template_singbox`}
                rows={6}
                className="font-mono text-xs"
                value={asStr(formState.subscribe_template_singbox)}
                onChange={(e) => setField('subscribe_template_singbox', e.target.value)}
              />
            </div>
          </div>

          <div className="flex justify-end">
            <Button
              type="button"
              disabled={settingsPending}
              onClick={() =>
                saveConfig([
                  'subscribe_path',
                  'reset_traffic_method',
                  'plan_change_enable',
                  'surplus_enable',
                  'show_info_to_server_enable',
                  'show_protocol_to_server_enable',
                  'subscribe_template_clashmeta',
                  'subscribe_template_singbox',
                ])
              }
            >
              <Save className="h-4 w-4" />
              <span>{t('settings.k073')}</span>
            </Button>
          </div>
        </TabsContent>

        {/* 5. Server Node Sync */}
        <TabsContent
          value="server"
          className="rounded-xl border border-border bg-surface p-6 space-y-5"
        >
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-1.5 sm:col-span-2">
              <Label htmlFor={`${fieldId}-server_token`}>{t('settings.k074')}</Label>
              <div className="flex gap-2">
                <Input id={`${fieldId}-server_token`}
                  type={tokenVisible ? 'text' : 'password'}
                  className="font-mono flex-1"
                  value={tokenVisible && revealedToken ? revealedToken : asStr(formState.server_token)}
                  onChange={(e) => {
                    setRevealedToken(null);
                    setField('server_token', e.target.value);
                  }}
                />
                <Button
                  type="button"
                  variant="outline"
                  size="icon"
                  title={tokenVisible ? t('settings.k099') : t('settings.k098')}
                  aria-label={tokenVisible ? t('settings.k099') : t('settings.k098')}
                  disabled={settingsPending}
                  onClick={() => {
                    if (tokenVisible) {
                      setTokenVisible(false);
                    } else if (revealedToken) {
                      setTokenVisible(true);
                    } else {
                      requestStepUp(async (creds) => {
                        await revealTokenMutation.mutateAsync(creds);
                      });
                    }
                  }}
                >
                  {tokenVisible ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="icon"
                  title={t('settings.k100')}
                  aria-label={t('settings.k100')}
                  onClick={() => void handleCopyToken()}
                >
                  <Copy className="h-4 w-4" />
                </Button>
                <Button type="button" variant="outline" onClick={() => setRotateDialogOpen(true)}>
                  <RefreshCw className="h-4 w-4" />
                  <span>{t('settings.k103')}</span>
                </Button>
              </div>
              {newToken && (
                <div className="rounded-lg border border-amber-500/40 bg-amber-500/10 p-3 space-y-2">
                  <p className="text-xs font-medium text-amber-600 dark:text-amber-400">
                    {t('settings.k106')}
                  </p>
                  <div className="flex gap-2">
                    <Input aria-label={t('settings.k074')} readOnly className="font-mono flex-1" value={newToken} />
                    <Button
                      type="button"
                      variant="outline"
                      size="icon"
                      title={t('settings.k100')}
                      aria-label={t('settings.k100')}
                      onClick={() => void copyText(newToken)}
                    >
                      <Copy className="h-4 w-4" />
                    </Button>
                  </div>
                </div>
              )}
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-server_pull_interval`}>{t('settings.k075')}</Label>
              <Input id={`${fieldId}-server_pull_interval`}
                type="number"
                value={asStr(formState.server_pull_interval, '60')}
                onChange={(e) => setField('server_pull_interval', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-server_push_interval`}>{t('settings.k076')}</Label>
              <Input id={`${fieldId}-server_push_interval`}
                type="number"
                value={asStr(formState.server_push_interval, '60')}
                onChange={(e) => setField('server_push_interval', e.target.value)}
              />
            </div>
            <div className="space-y-1.5 sm:col-span-2">
              <Label htmlFor={`${fieldId}-server_ws_url`}>{t('settings.k077')}</Label>
              <Input id={`${fieldId}-server_ws_url`}
                placeholder="wss://panel.example.com/ws"
                className="font-mono"
                value={asStr(formState.server_ws_url)}
                onChange={(e) => setField('server_ws_url', e.target.value)}
              />
            </div>
          </div>

          <div className="flex items-center justify-between border-t border-border pt-4">
            <div className="flex flex-col gap-2">
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch
                  checked={asBool(formState.server_ws_enable, true)}
                  onCheckedChange={(v) => setField('server_ws_enable', v)}
                />
                <span>{t('settings.k078')}</span>
              </label>
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch
                  checked={asBool(formState.fast_cutoff_enable, true)}
                  onCheckedChange={(v) => setField('fast_cutoff_enable', v)}
                />
                <span>{t('settings.k176')}</span>
              </label>
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch
                  checked={asBool(formState.real_ip_resolve_enable, true)}
                  onCheckedChange={(v) => setField('real_ip_resolve_enable', v)}
                />
                <span>{t('settings.k177')}</span>
              </label>
              <div className="space-y-1">
                <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                  <Switch
                    checked={nodeAuthRequireMachineToken}
                    onCheckedChange={(v) =>
                      setField('node_auth_require_machine_token', v)
                    }
                  />
                  <span>{t('settings.k178')}</span>
                </label>
                <p className="max-w-xl text-xs font-medium text-amber-600 dark:text-amber-400">
                  {t('settings.k179')}
                </p>
              </div>
            </div>

            <Button
              type="button"
              disabled={
                settingsPending
              }
              onClick={handleSaveServerConfig}
            >
              <Save className="h-4 w-4" />
              <span>{t('settings.k079')}</span>
            </Button>
          </div>

          <Dialog open={rotateDialogOpen} onOpenChange={setRotateDialogOpen}>
            <DialogContent>
              <DialogHeader>
                <DialogTitle>{t('settings.k104')}</DialogTitle>
                <DialogDescription>{t('settings.k105')}</DialogDescription>
              </DialogHeader>
              <div className="flex justify-end gap-2">
                <Button type="button" variant="outline" onClick={() => setRotateDialogOpen(false)}>
                  {t('settings.k107')}
                </Button>
                <Button
                  type="button"
                  disabled={settingsPending}
                  onClick={() => {
                    setRotateDialogOpen(false);
                    requestStepUp(async (creds) => {
                      await rotateTokenMutation.mutateAsync(creds);
                    });
                  }}
                >
                  {t('settings.k108')}
                </Button>
              </div>
            </DialogContent>
          </Dialog>

          <Dialog
            open={nodeAuthDialogOpen}
            onOpenChange={(open) => {
              if (!open && nodeAuthPendingRef.current) return;
              setNodeAuthDialogOpen(open);
              if (!open) {
                setNodeAuthPassword('');
                setNodeAuthCode('');
              }
            }}
          >
            <DialogContent>
              <DialogHeader>
                <DialogTitle>{t('settings.k180')}</DialogTitle>
                <DialogDescription>{t('settings.k181')}</DialogDescription>
              </DialogHeader>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-nodeAuthPassword`}>{t('settings.k182')}</Label>
                <Input id={`${fieldId}-nodeAuthPassword`}
                  type="password"
                  autoComplete="current-password"
                  disabled={nodeAuthPending}
                  value={nodeAuthPassword}
                  onChange={(e) => setNodeAuthPassword(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && nodeAuthPassword && !nodeAuthPending) {
                      void confirmNodeAuthRequireMachineToken();
                    }
                  }}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-nodeAuthCode`}>{t('settings.k233')}</Label>
                <Input id={`${fieldId}-nodeAuthCode`}
                  autoComplete="one-time-code"
                  disabled={nodeAuthPending}
                  value={nodeAuthCode}
                  onChange={(e) => setNodeAuthCode(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && nodeAuthPassword && !nodeAuthPending) {
                      void confirmNodeAuthRequireMachineToken();
                    }
                  }}
                />
              </div>
              <div className="flex justify-end gap-2">
                <Button
                  type="button"
                  variant="outline"
                  disabled={nodeAuthPending}
                  onClick={() => { if (!nodeAuthPendingRef.current) setNodeAuthDialogOpen(false); }}
                >
                  {t('settings.k107')}
                </Button>
                <Button
                  type="button"
                  disabled={
                    !nodeAuthPassword ||
                    settingsPending
                  }
                  onClick={() => void confirmNodeAuthRequireMachineToken()}
                >
                  {t('settings.k183')}
                </Button>
              </div>
            </DialogContent>
          </Dialog>
        </TabsContent>

        {/* 6. Invite & Commission */}
        <TabsContent
          value="invite"
          className="rounded-xl border border-border bg-surface p-6 space-y-5"
        >
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-invite_commission`}>{t('settings.k080')}</Label>
              <Input id={`${fieldId}-invite_commission`}
                type="number"
                value={asStr(formState.invite_commission, '10')}
                onChange={(e) => setField('invite_commission', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-invite_gen_limit`}>{t('settings.k081')}</Label>
              <Input id={`${fieldId}-invite_gen_limit`}
                type="number"
                value={asStr(formState.invite_gen_limit, '5')}
                onChange={(e) => setField('invite_gen_limit', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-commission_withdraw_limit`}>{t('settings.k082')}</Label>
              <Input id={`${fieldId}-commission_withdraw_limit`}
                type="number"
                value={asStr(formState.commission_withdraw_limit, '100')}
                onChange={(e) => setField('commission_withdraw_limit', e.target.value)}
              />
            </div>
            <div className="space-y-1.5 sm:col-span-3">
              <Label htmlFor={`${fieldId}-commission_withdraw_method_text`}>{t('settings.k083')}</Label>
              <Input id={`${fieldId}-commission_withdraw_method_text`}
                value={asStr(formState.commission_withdraw_method_text)}
                onChange={(e) => setField('commission_withdraw_method_text', e.target.value)}
              />
            </div>
          </div>

          <div className="flex flex-wrap gap-6 border-t border-border pt-4">
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.invite_force)}
                onCheckedChange={(v) => setField('invite_force', v)}
              />
              <span>{t('settings.k084')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.commission_first_time_enable, true)}
                onCheckedChange={(v) => setField('commission_first_time_enable', v)}
              />
              <span>{t('settings.k085')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.commission_auto_check_enable, true)}
                onCheckedChange={(v) => setField('commission_auto_check_enable', v)}
              />
              <span>{t('settings.k086')}</span>
            </label>
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.withdraw_close_enable)}
                onCheckedChange={(v) => setField('withdraw_close_enable', v)}
              />
              <span>{t('settings.k087')}</span>
            </label>
          </div>

          <div className="flex justify-end">
            <Button
              type="button"
              disabled={settingsPending}
              onClick={() =>
                saveConfig([
                  'invite_force',
                  'invite_commission',
                  'invite_gen_limit',
                  'commission_withdraw_limit',
                  'commission_withdraw_method',
                  'commission_first_time_enable',
                  'commission_auto_check_enable',
                  'withdraw_close_enable',
                ])
              }
            >
              <Save className="h-4 w-4" />
              <span>{t('settings.k088')}</span>
            </Button>
          </div>
        </TabsContent>

        {/* 7. Telegram Bot */}
        <TabsContent
          value="telegram"
          className="rounded-xl border border-border bg-surface p-6 space-y-5"
        >
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-telegram_bot_token`}>Telegram Bot Token</Label>
              <Input id={`${fieldId}-telegram_bot_token`}
                placeholder="123456789:ABCdefGHIjklMNO..."
                className="font-mono text-xs"
                value={asStr(formState.telegram_bot_token)}
                onChange={(e) => setField('telegram_bot_token', e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-telegram_discuss_link`}>{t('settings.k089')}</Label>
              <Input id={`${fieldId}-telegram_discuss_link`}
                placeholder="https://t.me/your_group"
                value={asStr(formState.telegram_discuss_link)}
                onChange={(e) => setField('telegram_discuss_link', e.target.value)}
              />
            </div>
            <div className="space-y-1.5 sm:col-span-2">
              <Label htmlFor={`${fieldId}-telegram_webhook_url`}>{t('settings.k184')}</Label>
              <Input id={`${fieldId}-telegram_webhook_url`}
                placeholder="https://hook.example.com"
                value={asStr(formState.telegram_webhook_url)}
                onChange={(e) => setField('telegram_webhook_url', e.target.value)}
              />
              <p className="text-xs text-muted-foreground">{t('settings.k185')}</p>
            </div>
          </div>

          <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border pt-4">
            <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch
                checked={asBool(formState.telegram_bot_enable)}
                onCheckedChange={(v) => setField('telegram_bot_enable', v)}
              />
              <span>{t('settings.k090')}</span>
            </label>

            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                variant="outline"
                disabled={settingsPending || !configQuery.isSuccess}
                onClick={() =>
                  requestStepUp(async (creds) => {
                    await webhookMutation.mutateAsync(creds);
                  })
                }
              >
                <Send className="h-4 w-4" />
                <span>{t('settings.k091')}</span>
              </Button>
              <Button
                type="button"
                disabled={settingsPending}
                onClick={() =>
                  saveConfig([
                    'telegram_bot_enable',
                    'telegram_bot_token',
                    'telegram_discuss_link',
                    'telegram_webhook_url',
                  ])
                }
              >
                <Save className="h-4 w-4" />
                <span>{t('settings.k092')}</span>
              </Button>
            </div>
          </div>
        </TabsContent>
      </Tabs>

      <Dialog
        open={stepUpAction !== null}
        onOpenChange={(open) => {
          if (!open && !configWriting.current) closeStepUp();
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t('settings.k230')}</DialogTitle>
            <DialogDescription>{t('settings.k231')}</DialogDescription>
          </DialogHeader>
          <div className="space-y-1.5">
            <Label htmlFor={`${fieldId}-stepUpPassword`}>{t('settings.k232')}</Label>
            <Input id={`${fieldId}-stepUpPassword`}
              type="password"
              autoComplete="current-password"
              disabled={stepUpPending}
              value={stepUpPassword}
              onChange={(e) => setStepUpPassword(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && stepUpPassword) void confirmStepUp();
              }}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor={`${fieldId}-stepUpCode`}>{t('settings.k233')}</Label>
            <Input id={`${fieldId}-stepUpCode`}
              autoComplete="one-time-code"
              disabled={stepUpPending}
              value={stepUpCode}
              onChange={(e) => setStepUpCode(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && stepUpPassword) void confirmStepUp();
              }}
            />
          </div>
          <div className="flex justify-end gap-2">
            <Button
              type="button"
              variant="outline"
              disabled={stepUpPending}
              onClick={() => { if (!configWriting.current) closeStepUp(); }}
            >
              {t('settings.k107')}
            </Button>
            <Button
              type="button"
              disabled={!stepUpPassword || stepUpPending}
              onClick={() => void confirmStepUp()}
            >
              {t('settings.k234')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </div>
  );
}
