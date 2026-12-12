import { Check, Globe, Monitor, Moon, Sun } from 'lucide-react';
import { Button } from '@/components/ui/button';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu';
import { SUPPORTED_LOCALES } from '@/locales/ui';
import { useI18n } from '@/providers/i18n';
import { useTheme, type ThemePreference } from '@/providers/theme';

export function TopControls() {
  const { locale, setLocale, locales, t } = useI18n();
  const { preference, setPreference } = useTheme();
  const themeOptions: { value: ThemePreference; label: string; icon: typeof Monitor }[] = [
    { value: 'system', label: t('theme.system'), icon: Monitor },
    { value: 'light', label: t('theme.light'), icon: Sun },
    { value: 'dark', label: t('theme.dark'), icon: Moon },
  ];
  const CurrentThemeIcon =
    preference === 'system' ? Monitor : preference === 'dark' ? Moon : Sun;

  return (
    <div className="flex items-center gap-1.5">
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button variant="outline" size="sm" className="gap-1.5 px-3">
            <Globe className="h-3.5 w-3.5 text-secondary" />
            <span className="hidden sm:inline">{locales[locale]}</span>
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-44 max-h-80 overflow-y-auto">
          {SUPPORTED_LOCALES.map((code) => (
            <DropdownMenuItem key={code} onClick={() => setLocale(code)}>
              <span className="flex-1">{locales[code]}</span>
              {locale === code && <Check className="h-3.5 w-3.5 text-brand" />}
            </DropdownMenuItem>
          ))}
        </DropdownMenuContent>
      </DropdownMenu>

      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button
            variant="outline"
            size="icon"
            aria-label={t('theme.system')}
            title={t('theme.system')}
          >
            <CurrentThemeIcon className="h-4 w-4" />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-40">
          {themeOptions.map(({ value, label, icon: Icon }) => (
            <DropdownMenuItem key={value} onClick={() => setPreference(value)}>
              <Icon className="h-3.5 w-3.5" />
              <span className="flex-1">{label}</span>
              {preference === value && <Check className="h-3.5 w-3.5 text-brand" />}
            </DropdownMenuItem>
          ))}
        </DropdownMenuContent>
      </DropdownMenu>
    </div>
  );
}
