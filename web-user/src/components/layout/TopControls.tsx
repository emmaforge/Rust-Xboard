import { Check, Globe, Moon, Sun } from 'lucide-react';
import { Button } from '@/components/ui/button';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu';
import { SUPPORTED_LOCALES } from '@/locales/ui';
import { useI18n } from '@/providers/i18n';
import { useTheme } from '@/providers/theme';

export function TopControls() {
  const { locale, setLocale, locales, t } = useI18n();
  const { theme, toggleTheme } = useTheme();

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

      <Button
        variant="outline"
        size="icon"
        onClick={toggleTheme}
        aria-label={theme === 'dark' ? t('theme.light') : t('theme.dark')}
        title={theme === 'dark' ? t('theme.light') : t('theme.dark')}
      >
        {theme === 'dark' ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
      </Button>
    </div>
  );
}
