import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useState,
  useSyncExternalStore,
} from 'react';
import { en } from './en';
import { zh } from './zh';

export type Locale = 'zh' | 'en';

export const LOCALES: readonly { code: Locale; label: string }[] = [
  { code: 'zh', label: '中文' },
  { code: 'en', label: 'English' },
] as const;

const STORAGE_KEY = 'xboard_admin_locale';

const DICTS: Record<Locale, Record<string, string>> = {
  zh: zh as unknown as Record<string, string>,
  en,
};

function readInitialLocale(): Locale {
  try {
    const saved = window.localStorage.getItem(STORAGE_KEY);
    if (saved === 'zh' || saved === 'en') return saved;
  } catch {
    // ignore
  }
  return 'zh';
}

let currentLocale: Locale = readInitialLocale();
const listeners = new Set<() => void>();

function emitLocaleChange(): void {
  listeners.forEach((fn) => fn());
}

export function getLocale(): Locale {
  return currentLocale;
}

export function setLocale(next: Locale): void {
  if (next !== 'zh' && next !== 'en') return;
  if (next === currentLocale) return;
  currentLocale = next;
  try {
    window.localStorage.setItem(STORAGE_KEY, next);
  } catch {
    // ignore
  }
  emitLocaleChange();
}

export type TranslateParams = Record<string, string | number | undefined>;

export function t(key: string, params?: TranslateParams): string {
  const dict = DICTS[currentLocale];
  const raw = dict[key] ?? DICTS.zh[key];
  const text = typeof raw === 'string' ? raw : key;
  if (!params) return text;
  return text.replace(/\{(\w+)\}/g, (_m, name: string) => {
    const v = params[name];
    return v === undefined || v === null ? '' : String(v);
  });
}

function subscribeLocale(onChange: () => void): () => void {
  listeners.add(onChange);
  return () => {
    listeners.delete(onChange);
  };
}

export function useLocale(): { locale: Locale; setLocale: (next: Locale) => void } {
  const locale = useSyncExternalStore(subscribeLocale, getLocale, getLocale);
  return { locale, setLocale };
}

/** Reactive `t`: identity changes when the locale changes, so it is safe
 *  to list in `useMemo`/`useCallback` dependency arrays. */
export function useT(): (key: string, params?: TranslateParams) => string {
  const { locale } = useLocale();
  return useCallback(
    (key: string, params?: TranslateParams) => t(key, params),
    [locale],
  );
}

const I18nContext = createContext<{ locale: Locale }>({ locale: currentLocale });

export function I18nProvider({ children }: { children: ReactNode }) {
  const [locale, setLocaleState] = useState<Locale>(currentLocale);

  useEffect(() => {
    const onChange = () => setLocaleState(currentLocale);
    listeners.add(onChange);
    return () => {
      listeners.delete(onChange);
    };
  }, []);

  useEffect(() => {
    document.documentElement.lang = locale === 'zh' ? 'zh-CN' : 'en';
  }, [locale]);

  return <I18nContext.Provider value={{ locale }}>{children}</I18nContext.Provider>;
}

export function useI18n(): { locale: Locale } {
  return useContext(I18nContext);
}
