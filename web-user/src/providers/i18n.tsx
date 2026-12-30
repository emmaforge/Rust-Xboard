import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
} from 'react';
import enUSBackend from '@/locales/backend/en-US.json';
import zhCNBackend from '@/locales/backend/zh-CN.json';
import {
  isRtlLocale,
  LOCALE_LABELS,
  STATIC_UI_MESSAGES,
  SUPPORTED_LOCALES,
  type SupportedLocale,
  UI_MESSAGES_LOADERS,
} from '@/locales/ui';

const LOCALE_STORAGE_KEY = 'xboard_locale';

/** Backend-driven dictionaries bundled with the entry chunk (default + fallback locales). */
const STATIC_BACKEND_MESSAGES: Partial<Record<SupportedLocale, Record<string, string>>> = {
  'zh-CN': zhCNBackend,
  'en-US': enUSBackend,
};

const BACKEND_MESSAGE_LOADERS: Record<
  SupportedLocale,
  () => Promise<{ default: Record<string, string> }>
> = {
  'zh-CN': () => Promise.resolve({ default: zhCNBackend }),
  'en-US': () => Promise.resolve({ default: enUSBackend }),
  'zh-TW': () => import('@/locales/backend/zh-TW.json'),
  'fr-FR': () => import('@/locales/backend/fr-FR.json'),
  'ja-JP': () => import('@/locales/backend/ja-JP.json'),
  'ru-RU': () => import('@/locales/backend/ru-RU.json'),
  'es-ES': () => import('@/locales/backend/es-ES.json'),
  'ar-SA': () => import('@/locales/backend/ar-SA.json'),
};

interface LocaleTables {
  ui: Record<string, string>;
  backend: Record<string, string>;
}

const tableCache = new Map<SupportedLocale, Promise<LocaleTables>>();

function loadLocaleTables(locale: SupportedLocale): Promise<LocaleTables> {
  const cached = tableCache.get(locale);
  if (cached) {
    return cached;
  }
  const loaded = Promise.all([
    UI_MESSAGES_LOADERS[locale](),
    BACKEND_MESSAGE_LOADERS[locale](),
  ]).then(([ui, backend]) => ({ ui: ui.MESSAGES, backend: backend.default }));
  tableCache.set(locale, loaded);
  loaded.catch(() => {
    if (tableCache.get(locale) === loaded) tableCache.delete(locale);
  });
  return loaded;
}

function isSupportedLocale(val: string | null): val is SupportedLocale {
  return val !== null && (SUPPORTED_LOCALES as readonly string[]).includes(val);
}

function detectInitialLocale(): SupportedLocale {
  try {
    const saved = window.localStorage.getItem(LOCALE_STORAGE_KEY);
    if (isSupportedLocale(saved)) {
      return saved;
    }
  } catch {
    // ignore storage errors
  }
  const candidates = (navigator.languages?.length ? navigator.languages : [navigator.language]).map(
    (l) => l.toLowerCase(),
  );
  for (const nav of candidates) {
    const hit = matchNavigatorLocale(nav);
    if (hit) return hit;
  }
  return 'zh-CN';
}

function matchNavigatorLocale(nav: string): SupportedLocale | null {
  if (
    nav.startsWith('zh-tw') ||
    nav.startsWith('zh-hk') ||
    nav.startsWith('zh-mo') ||
    nav.includes('zh-hant')
  ) {
    return 'zh-TW';
  }
  if (nav.startsWith('zh')) return 'zh-CN';
  if (nav.startsWith('fr')) return 'fr-FR';
  if (nav.startsWith('ja')) return 'ja-JP';
  if (nav.startsWith('ru')) return 'ru-RU';
  if (nav.startsWith('es')) return 'es-ES';
  if (nav.startsWith('ar')) return 'ar-SA';
  if (nav.startsWith('en')) return 'en-US';
  return null;
}

export interface I18nContextValue {
  locale: SupportedLocale;
  dir: 'ltr' | 'rtl';
  setLocale: (next: SupportedLocale) => void;
  t: (key: string, params?: Record<string, string | number>) => string;
  locales: typeof LOCALE_LABELS;
}

const I18nContext = createContext<I18nContextValue | null>(null);

interface LoadedTables {
  locale: SupportedLocale;
  tables: LocaleTables;
}

const INTERNAL_DETAIL_RE =
  /stripe|alipay|epay|btcpay|coinbase|coinpayments|mgate|paypal|app_url|bot token|private key|secret|webhook|trusted_proxies|secure_path|server_token|not configured|未配置|请联系管理员|管理员设置|支付宝|微信支付|支付网关|支付二维码|支付平台|网关|\/api\/v[12]\/|https?:\/\//i;

/** M01 strict mode: unknown keys / internal-detail raw messages never
 * render verbatim — they collapse to a vague prompt. Safe backend
 * business sentences (already fuzzed server-side) still display. */
function strictFallback(key: string, generic: string): string {
  if (/^[a-z][a-zA-Z0-9]*(\.[a-zA-Z0-9]+)+$/.test(key)) return generic;
  if (INTERNAL_DETAIL_RE.test(key)) return generic;
  if (/[a-z]+_[a-z_]+/.test(key)) return generic;
  return key;
}

export function I18nProvider({ children }: { children: ReactNode }) {
  const [locale, setLocaleState] = useState<SupportedLocale>(detectInitialLocale);
  const [loaded, setLoaded] = useState<LoadedTables | null>(null);
  const dir: 'ltr' | 'rtl' = isRtlLocale(locale) ? 'rtl' : 'ltr';

  // Fetch the selected locale's dictionaries (cached after the first load);
  // `t` falls back to the static zh-CN / en-US tables until they arrive.
  useEffect(() => {
    let active = true;
    loadLocaleTables(locale)
      .then((tables) => {
        if (active) setLoaded({ locale, tables });
      })
      .catch(() => {
        // Static fallback tables keep rendering; retry on next switch.
      });
    return () => {
      active = false;
    };
  }, [locale]);

  const setLocale = useCallback((next: SupportedLocale) => {
    setLocaleState(next);
    try {
      window.localStorage.setItem(LOCALE_STORAGE_KEY, next);
    } catch {
      // ignore
    }
  }, []);

  useEffect(() => {
    document.documentElement.lang = locale;
    document.documentElement.dir = dir;
  }, [dir, locale]);

  const t = useCallback(
    (key: string, params?: Record<string, string | number>): string => {
      const current = loaded?.locale === locale ? loaded.tables : undefined;
      const pick = (table: Record<string, string> | undefined) =>
        table && Object.prototype.hasOwnProperty.call(table, key) ? table[key] : undefined;
      let template =
        pick(current?.ui) ??
        pick(current?.backend) ??
        pick(STATIC_UI_MESSAGES[locale]) ??
        pick(STATIC_BACKEND_MESSAGES[locale]) ??
        pick(STATIC_UI_MESSAGES['en-US']) ??
        pick(STATIC_BACKEND_MESSAGES['en-US']) ??
        pick(STATIC_UI_MESSAGES['zh-CN']) ??
        pick(STATIC_BACKEND_MESSAGES['zh-CN']) ??
        strictFallback(
          key,
          current?.backend['Request failed, please try again later'] ??
            STATIC_BACKEND_MESSAGES[locale]?.['Request failed, please try again later'] ??
            'Request failed, please try again later',
        );

      if (params) {
        // Single pass, longest names first: values are never re-scanned
        // and :count cannot clobber :countTotal.
        const names = Object.keys(params).sort((a, b) => b.length - a.length);
        if (names.length > 0) {
          const re = new RegExp(
            `:(${names.map((n) => n.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('|')})(?![A-Za-z0-9_])`,
            'g',
          );
          template = template.replace(re, (_m, name: string) => String(params[name]));
        }
      }
      return template;
    },
    [locale, loaded],
  );

  const value = useMemo<I18nContextValue>(
    () => ({
      locale,
      dir,
      setLocale,
      t,
      locales: LOCALE_LABELS,
    }),
    [dir, locale, setLocale, t],
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n(): I18nContextValue {
  const ctx = useContext(I18nContext);
  if (!ctx) {
    throw new Error('useI18n must be used within I18nProvider');
  }
  return ctx;
}
