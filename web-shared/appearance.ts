import { createContext, useCallback, useContext, useEffect, useMemo, useState } from 'react';

export type ThemeMode = 'light' | 'dark';
/** User preference: 'system' follows the device (prefers-color-scheme)
 * live; 'light'/'dark' are manual overrides. Default is 'system'. */
export type ThemePreference = 'system' | ThemeMode;

function readInitialPreference(storageKey: string): ThemePreference {
  try {
    const saved = window.localStorage.getItem(storageKey);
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

export const ThemeContext = createContext<ThemeContextValue | null>(null);

export function useAppearance(storageKey: string) {
  const [preference, setPreference] = useState<ThemePreference>(() => readInitialPreference(storageKey));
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
  }, [theme]);

  // Persist only the preference — never the resolved mode, otherwise a
  // system-derived value would silently become a manual override.
  useEffect(() => {
    try {
      window.localStorage.setItem(storageKey, preference);
    } catch {
      // ignore
    }
  }, [storageKey, preference]);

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

  return useMemo(
    () => ({ theme, preference, setPreference, toggleTheme, setTheme }),
    [theme, preference, toggleTheme, setTheme],
  );

}

export function useTheme(): ThemeContextValue {
  const ctx = useContext(ThemeContext);
  if (!ctx) {
    throw new Error('useTheme must be used within ThemeProvider');
  }
  return ctx;
}
