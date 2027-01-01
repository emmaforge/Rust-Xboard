import { type ReactNode, useEffect, useState } from 'react';
import { ThemeContext, useAppearance, type ThemeMode } from '../../../web-shared/appearance';
export { useTheme, type ThemeMode, type ThemePreference } from '../../../web-shared/appearance';
import { adminPathParams, apiClient, readStoredAdminAuth, unwrapEnvelope } from '@/api/client';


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
  green: {
    light: {
      brand: '#0f766e',
      brandHover: '#0b5a54',
      brandSoft: 'rgba(15, 118, 110, 0.15)',
      brandFg: '#ffffff',
      brandDeep: '#0f766e',
      brandBright: '#0f766e',
    },
    dark: {
      brand: '#5fb3ba',
      brandHover: '#7cc4cb',
      brandSoft: 'rgba(95, 179, 186, 0.16)',
      brandFg: '#06272b',
      brandDeep: '#5fb3ba',
      brandBright: '#5fb3ba',
    },
  },
  blue: {
    light: {
      brand: '#0066ff',
      brandHover: '#004fc4',
      brandSoft: 'rgba(0, 102, 255, 0.14)',
      brandFg: '#ffffff',
      brandDeep: '#0066ff',
      brandBright: '#0066ff',
    },
    dark: {
      brand: '#60a5fa',
      brandHover: '#93c5fd',
      brandSoft: 'rgba(96, 165, 250, 0.14)',
      brandFg: '#0b1526',
      brandDeep: '#60a5fa',
      brandBright: '#60a5fa',
    },
  },
  black: {
    light: {
      brand: '#0f172a',
      brandHover: '#1e293b',
      brandSoft: 'rgba(15, 23, 42, 0.08)',
      brandFg: '#ffffff',
      brandDeep: '#0f172a',
      brandBright: '#0f172a',
    },
    dark: {
      brand: '#e2e8f0',
      brandHover: '#f1f5f9',
      brandSoft: 'rgba(226, 232, 240, 0.12)',
      brandFg: '#0f172a',
      brandDeep: '#e2e8f0',
      brandBright: '#e2e8f0',
    },
  },
  darkblue: {
    light: {
      brand: '#1e40af',
      brandHover: '#1e3a8a',
      brandSoft: 'rgba(30, 64, 175, 0.1)',
      brandFg: '#ffffff',
      brandDeep: '#1e40af',
      brandBright: '#1e40af',
    },
    dark: {
      brand: '#818cf8',
      brandHover: '#a5b4fc',
      brandSoft: 'rgba(129, 140, 248, 0.14)',
      brandFg: '#101736',
      brandDeep: '#818cf8',
      brandBright: '#818cf8',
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

export function ThemeProvider({ children }: { children: ReactNode }) {
  const value = useAppearance(THEME_STORAGE_KEY);
  const [color, setColor] = useState<string>(readCachedColor);
  useEffect(() => applyBrandColor(value.theme, color), [value.theme, color]);

  useEffect(() => {
    let cancelled = false;
    const onColor = (event: Event) => {
      const detail = (event as CustomEvent<string>).detail;
      if (typeof detail !== 'string') return;
      // A save or switch made after startup takes priority over the initial read.
      cancelled = true;
      setColor(detail);
    };
    window.addEventListener(ADMIN_THEME_COLOR_EVENT, onColor);
    if (readStoredAdminAuth()) void (async () => {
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
      window.removeEventListener(ADMIN_THEME_COLOR_EVENT, onColor);
    };
  }, []);

  return <ThemeContext.Provider value={value}>{children}</ThemeContext.Provider>;
}
