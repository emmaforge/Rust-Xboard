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
  /** Accent on paper-coloured surfaces (sidebar active pill). */
  brandDeep: string;
  /** Accent on ink surfaces (hero rails, dark panels). */
  brandBright: string;
}

const BRAND_PALETTES: Record<
  string,
  { light: BrandPalette; dark: BrandPalette }
> = {
  // EZ cobalt: admin default, matched to the EZ user frontend.
  // Key stays 'green' for stored theme_color compatibility.
  green: {
    light: {
      brand: '#2459c9',
      brandHover: '#1d4db0',
      brandSoft: 'rgba(36, 89, 201, 0.10)',
      brandFg: '#ffffff',
      brandDeep: '#18408f',
      brandBright: '#7aa5e8',
    },
    dark: {
      brand: '#356bd6',
      brandHover: '#4a7ede',
      brandSoft: 'rgba(111, 157, 240, 0.16)',
      brandFg: '#ffffff',
      brandDeep: '#2459c9',
      brandBright: '#9ec2ff',
    },
  },
  blue: {
    light: {
      brand: '#2f5d8a',
      brandHover: '#264a6e',
      brandSoft: 'rgba(47, 93, 138, 0.10)',
      brandFg: '#ffffff',
      brandDeep: '#2f5d8a',
      brandBright: '#93b8d8',
    },
    dark: {
      brand: '#7aa8cf',
      brandHover: '#93b8d8',
      brandSoft: 'rgba(122, 168, 207, 0.16)',
      brandFg: '#10222f',
      brandDeep: '#264a6e',
      brandBright: '#93b8d8',
    },
  },
  black: {
    light: {
      brand: '#2b2b29',
      brandHover: '#1a1a18',
      brandSoft: 'rgba(43, 43, 41, 0.08)',
      brandFg: '#ffffff',
      brandDeep: '#2b2b29',
      brandBright: '#c9c7bf',
    },
    dark: {
      brand: '#e8e6e0',
      brandHover: '#f2f1ec',
      brandSoft: 'rgba(232, 230, 224, 0.14)',
      brandFg: '#1a1a18',
      brandDeep: '#2b2b29',
      brandBright: '#c9c7bf',
    },
  },
  darkblue: {
    light: {
      brand: '#3a4a7a',
      brandHover: '#2e3a61',
      brandSoft: 'rgba(58, 74, 122, 0.10)',
      brandFg: '#ffffff',
      brandDeep: '#3a4a7a',
      brandBright: '#a3b0d8',
    },
    dark: {
      brand: '#93a3cf',
      brandHover: '#a3b0d8',
      brandSoft: 'rgba(147, 163, 207, 0.16)',
      brandFg: '#141b2e',
      brandDeep: '#2e3a61',
      brandBright: '#a3b0d8',
    },
  },
};

const BRAND_VARS: [string, keyof BrandPalette][] = [
  ['--brand', 'brand'],
  ['--brand-hover', 'brandHover'],
  ['--brand-soft', 'brandSoft'],
  ['--brand-fg', 'brandFg'],
  ['--brand-deep', 'brandDeep'],
  ['--brand-bright', 'brandBright'],
];


function applyBrandColor(mode: ThemeMode, color: string): void {
  const root = document.documentElement;
  const palette = Object.hasOwn(BRAND_PALETTES, color) ? BRAND_PALETTES[color] : undefined;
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
