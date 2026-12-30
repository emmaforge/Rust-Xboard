import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
} from 'react';

export type ThemeMode = 'light' | 'dark';
/** User preference: 'system' follows the device (prefers-color-scheme)
 * live; 'light'/'dark' are manual overrides. Default is 'system'. */
export type ThemePreference = 'system' | ThemeMode;

const THEME_STORAGE_KEY = 'xboard_theme';

/**
 * WS3 Phase 1 — portal theme (CSS-variable skin + config) injected by the
 * server as `window.__XBOARD_THEME__`. `theme_color` maps to the brand
 * variables the portal stylesheet reads; `default` means "no override, use
 * the SPA's built-in brand". `background_url` (http(s) only) becomes the
 * page background image. `theme.css` is linked server-side. (Legacy
 * `custom_html` was removed 2026-12-28 and is never injected.)
 */
interface PortalBrandPalette {
  brand: string;
  brandHover: string;
  brandSoft: string;
  brandFg: string;
}

const PORTAL_BRAND_PALETTES: Record<
  string,
  { light: PortalBrandPalette; dark: PortalBrandPalette }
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

const PORTAL_BRAND_VARS: [string, keyof PortalBrandPalette][] = [
  ['--brand', 'brand'],
  ['--brand-hover', 'brandHover'],
  ['--brand-soft', 'brandSoft'],
  ['--brand-fg', 'brandFg'],
];

function applyPortalTheme(mode: ThemeMode): void {
  const root = document.documentElement;
  const portal = window.__XBOARD_THEME__;
  const config = portal?.config ?? {};
  const color = typeof config.theme_color === 'string' ? config.theme_color : 'default';
  const palette = Object.hasOwn(PORTAL_BRAND_PALETTES, color) ? PORTAL_BRAND_PALETTES[color] : undefined;
  if (palette) {
    const vars = palette[mode];
    for (const [cssVar, key] of PORTAL_BRAND_VARS) {
      root.style.setProperty(cssVar, vars[key]);
    }
  } else {
    for (const [cssVar] of PORTAL_BRAND_VARS) {
      root.style.removeProperty(cssVar);
    }
  }

  const backgroundUrl =
    typeof config.background_url === 'string' ? config.background_url.trim() : '';
  let validBackground = '';
  if (backgroundUrl) {
    try {
      const parsed = new URL(backgroundUrl, window.location.origin);
      if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
        validBackground = parsed.toString();
      }
    } catch {
      // Invalid URL: leave the background untouched.
    }
  }
  if (validBackground) {
    document.body.style.backgroundImage = `url("${validBackground.replace(/"/g, '%22')}")`;
    document.body.style.backgroundSize = 'cover';
    document.body.style.backgroundPosition = 'center';
  } else {
    document.body.style.backgroundImage = '';
    document.body.style.backgroundSize = '';
    document.body.style.backgroundPosition = '';
  }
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
  setTheme: (mode: ThemeMode) => void;
}

const ThemeContext = createContext<ThemeContextValue | null>(null);

export function ThemeProvider({ children }: { children: ReactNode }) {
  const [preference, setPreference] = useState<ThemePreference>(readInitialPreference);
  const [systemTheme, setSystemTheme] = useState<ThemeMode>(readSystemTheme);
  const theme: ThemeMode = preference === 'system' ? systemTheme : preference;

  useEffect(() => {
    const root = document.documentElement;
    if (theme === 'dark') {
      root.classList.add('dark');
    } else {
      root.classList.remove('dark');
    }
    root.style.colorScheme = theme;
    applyPortalTheme(theme);
  }, [theme]);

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

  const setTheme = useCallback((mode: ThemeMode) => {
    setPreference(mode);
  }, []);

  const toggleTheme = useCallback(() => {
    setPreference((prev) => (prev === 'system' ? 'light' : prev === 'light' ? 'dark' : 'system'));
  }, []);

  const value = useMemo(
    () => ({ theme, preference, setPreference, toggleTheme, setTheme }),
    [theme, preference, toggleTheme, setTheme],
  );

  return <ThemeContext.Provider value={value}>{children}</ThemeContext.Provider>;
}

export function useTheme(): ThemeContextValue {
  const ctx = useContext(ThemeContext);
  if (!ctx) {
    throw new Error('useTheme must be used within ThemeProvider');
  }
  return ctx;
}
