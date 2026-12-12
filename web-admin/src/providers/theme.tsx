import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
} from 'react';
import { adminPathParams, apiClient, readStoredAdminAuth, unwrapEnvelope } from '@/api/client';

export type ThemeMode = 'light' | 'dark';
/** User preference: 'system' follows the device (prefers-color-scheme)
 * live; 'light'/'dark' are manual overrides. Default is 'system'. */
export type ThemePreference = 'system' | ThemeMode;

const THEME_STORAGE_KEY = 'xboard_admin_theme';
const THEME_COLOR_STORAGE_KEY = 'xboard_admin_theme_color';
export const ADMIN_THEME_COLOR_EVENT = 'xboard:admin-theme-color';

/**
 * Admin follows the theme-management selection (theme_color) the same way
 * the portal does: brand CSS variables are overridden from the palette
 * below; `default`/unknown removes the override. The color is fetched from
 * getThemes once an admin session exists and cached in localStorage so the
 * login page and first paint already use it. ThemesPage dispatches
 * ADMIN_THEME_COLOR_EVENT after save/switch for instant application.
 */
interface BrandPalette {
  brand: string;
  brandHover: string;
  brandSoft: string;
  brandFg: string;
}

const BRAND_PALETTES: Record<
  string,
  { light: BrandPalette; dark: BrandPalette }
> = {
  // Original Xboard default green (primaryColor #316C72 in the
  // original theme bundle; config label 默认(绿色)).
  green: {
    light: {
      brand: '#0f766e',
      brandHover: '#0b5a54',
      brandSoft: 'rgba(15, 118, 110, 0.15)',
      brandFg: '#ffffff',
    },
    dark: {
      brand: '#5fb3ba',
      brandHover: '#7cc4cb',
      brandSoft: 'rgba(95, 179, 186, 0.16)',
      brandFg: '#06272b',
    },
  },
  blue: {
    light: {
      brand: '#0066ff',
      brandHover: '#004fc4',
      brandSoft: 'rgba(0, 102, 255, 0.14)',
      brandFg: '#ffffff',
    },
    dark: {
      brand: '#60a5fa',
      brandHover: '#93c5fd',
      brandSoft: 'rgba(96, 165, 250, 0.14)',
      brandFg: '#0b1526',
    },
  },
  black: {
    light: {
      brand: '#0f172a',
      brandHover: '#1e293b',
      brandSoft: 'rgba(15, 23, 42, 0.08)',
      brandFg: '#ffffff',
    },
    dark: {
      brand: '#e2e8f0',
      brandHover: '#f1f5f9',
      brandSoft: 'rgba(226, 232, 240, 0.12)',
      brandFg: '#0f172a',
    },
  },
  darkblue: {
    light: {
      brand: '#1e40af',
      brandHover: '#1e3a8a',
      brandSoft: 'rgba(30, 64, 175, 0.1)',
      brandFg: '#ffffff',
    },
    dark: {
      brand: '#818cf8',
      brandHover: '#a5b4fc',
      brandSoft: 'rgba(129, 140, 248, 0.14)',
      brandFg: '#101736',
    },
  },
};

const BRAND_VARS: [string, keyof BrandPalette][] = [
  ['--brand', 'brand'],
  ['--brand-hover', 'brandHover'],
  ['--brand-soft', 'brandSoft'],
  ['--brand-fg', 'brandFg'],
];


function applyBrandColor(mode: ThemeMode, color: string): void {
  const root = document.documentElement;
  const palette = BRAND_PALETTES[color];
  if (palette) {
    const vars = palette[mode];
    for (const [cssVar, key] of BRAND_VARS) {
      root.style.setProperty(cssVar, vars[key]);
    }
  } else {
    for (const [cssVar] of BRAND_VARS) {
      root.style.removeProperty(cssVar);
    }
  }
}

function readCachedColor(): string {
  try {
    return window.localStorage.getItem(THEME_COLOR_STORAGE_KEY) ?? 'default';
  } catch {
    return 'default';
  }
}

export function setAdminThemeColor(color: string): void {
  try {
    window.localStorage.setItem(THEME_COLOR_STORAGE_KEY, color);
  } catch {
    // ignore
  }
  window.dispatchEvent(new CustomEvent<string>(ADMIN_THEME_COLOR_EVENT, { detail: color }));
}

function readInitialPreference(): ThemePreference {
  try {
    const saved = window.localStorage.getItem(THEME_STORAGE_KEY);
    if (saved === 'system' || saved === 'light' || saved === 'dark') return saved;
  } catch {
    // ignore
  }
  return 'system';
}

function readSystemTheme(): ThemeMode {
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

interface ThemeContextValue {
  /** Resolved mode actually applied. */
  theme: ThemeMode;
  preference: ThemePreference;
  setPreference: (preference: ThemePreference) => void;
  toggleTheme: () => void;
}

const ThemeContext = createContext<ThemeContextValue | null>(null);

export function ThemeProvider({ children }: { children: ReactNode }) {
  const [preference, setPreference] = useState<ThemePreference>(readInitialPreference);
  const [systemTheme, setSystemTheme] = useState<ThemeMode>(readSystemTheme);
  const theme: ThemeMode = preference === 'system' ? systemTheme : preference;
  const [color, setColor] = useState<string>(readCachedColor);

  useEffect(() => {
    const root = document.documentElement;
    if (theme === 'dark') {
      root.classList.add('dark');
    } else {
      root.classList.remove('dark');
    }
    root.style.colorScheme = theme;
    applyBrandColor(theme, color);
  }, [theme, color]);

  // Persist only the preference — never the resolved mode, otherwise a
  // system-derived value would silently become a manual override.
  useEffect(() => {
    try {
      window.localStorage.setItem(THEME_STORAGE_KEY, preference);
    } catch {
      // ignore
    }
  }, [preference]);

  // Live-follow device appearance changes while preference is 'system'
  // (resolved theme recomputes; manual overrides ignore this).
  useEffect(() => {
    const mq = window.matchMedia('(prefers-color-scheme: dark)');
    const onChange = () => setSystemTheme(mq.matches ? 'dark' : 'light');
    onChange();
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, []);

  useEffect(() => {
    const onColor = (event: Event) => {
      const detail = (event as CustomEvent<string>).detail;
      if (typeof detail === 'string') setColor(detail);
    };
    window.addEventListener(ADMIN_THEME_COLOR_EVENT, onColor);
    return () => window.removeEventListener(ADMIN_THEME_COLOR_EVENT, onColor);
  }, []);

  useEffect(() => {
    if (!readStoredAdminAuth()) return;
    let cancelled = false;
    void (async () => {
      try {
        const data = unwrapEnvelope(
          await apiClient.GET('/api/v2/{secure_path}/theme/getThemes', {
            params: { path: adminPathParams() },
          }),
        );
        if (cancelled) return;
        const active = data.themes.find((entry) => entry.name === data.active);
        const config = (active?.config ?? {}) as Record<string, unknown>;
        const fetched = typeof config.theme_color === 'string' ? config.theme_color : 'default';
        setAdminThemeColor(fetched);
      } catch {
        // Keep cached color; theme color is cosmetic.
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const toggleTheme = useCallback(() => {
    setPreference((prev) => (prev === 'system' ? 'light' : prev === 'light' ? 'dark' : 'system'));
  }, []);

  const value = useMemo(
    () => ({ theme, preference, setPreference, toggleTheme }),
    [theme, preference, toggleTheme],
  );

  return <ThemeContext.Provider value={value}>{children}</ThemeContext.Provider>;
}

export function useTheme(): ThemeContextValue {
  const ctx = useContext(ThemeContext);
  if (!ctx) throw new Error('useTheme must be used within ThemeProvider');
  return ctx;
}
