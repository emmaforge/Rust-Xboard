import { MESSAGES as EN_US_MESSAGES } from './messages/en-US';
import { MESSAGES as ZH_CN_MESSAGES } from './messages/zh-CN';

export type SupportedLocale =
  | 'zh-CN'
  | 'zh-TW'
  | 'en-US'
  | 'fr-FR'
  | 'ja-JP'
  | 'ru-RU'
  | 'es-ES'
  | 'ar-SA';

export const SUPPORTED_LOCALES: readonly SupportedLocale[] = [
  'zh-CN',
  'zh-TW',
  'en-US',
  'fr-FR',
  'ja-JP',
  'ru-RU',
  'es-ES',
  'ar-SA',
] as const;

export const LOCALE_LABELS: Record<SupportedLocale, string> = {
  'zh-CN': '简体中文',
  'zh-TW': '繁體中文',
  'en-US': 'English',
  'fr-FR': 'Français',
  'ja-JP': '日本語',
  'ru-RU': 'Русский',
  'es-ES': 'Español',
  'ar-SA': 'العربية',
};

export function isRtlLocale(locale: SupportedLocale): boolean {
  return locale === 'ar-SA';
}

/**
 * Dictionaries bundled into the entry chunk: the default locale and the
 * universal fallback render synchronously without an extra network round-trip.
 */
export const STATIC_UI_MESSAGES: Partial<Record<SupportedLocale, Record<string, string>>> = {
  'zh-CN': ZH_CN_MESSAGES,
  'en-US': EN_US_MESSAGES,
};

/**
 * Per-locale dictionary loaders. Non-static locales are fetched only when
 * selected; the static ones resolve synchronously to avoid duplicate chunks.
 */
export const UI_MESSAGES_LOADERS: Record<
  SupportedLocale,
  () => Promise<{ MESSAGES: Record<string, string> }>
> = {
  'zh-CN': () => Promise.resolve({ MESSAGES: ZH_CN_MESSAGES }),
  'en-US': () => Promise.resolve({ MESSAGES: EN_US_MESSAGES }),
  'zh-TW': () => import('./messages/zh-TW'),
  'fr-FR': () => import('./messages/fr-FR'),
  'ja-JP': () => import('./messages/ja-JP'),
  'ru-RU': () => import('./messages/ru-RU'),
  'es-ES': () => import('./messages/es-ES'),
  'ar-SA': () => import('./messages/ar-SA'),
};
