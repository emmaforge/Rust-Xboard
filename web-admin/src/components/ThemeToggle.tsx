import { Check, Monitor, Moon, Sun } from 'lucide-react';
import { Button } from '@/components/ui/button';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown';
import { t } from '@/i18n';
import { useTheme, type ThemePreference } from '@/providers/theme';

const OPTIONS: { value: ThemePreference; labelKey: string; icon: typeof Monitor }[] = [
  { value: 'system', labelKey: 'shell.k022', icon: Monitor },
  { value: 'light', labelKey: 'shell.k023', icon: Sun },
  { value: 'dark', labelKey: 'shell.k024', icon: Moon },
];

/** Appearance picker: follow device (default) or manual light/dark. */
export function ThemeToggle() {
  const { preference, setPreference } = useTheme();
  const CurrentIcon =
    preference === 'system' ? Monitor : preference === 'dark' ? Moon : Sun;
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button
          type="button"
          variant="outline"
          size="icon"
          aria-label={t('shell.k018')}
          title={t('shell.k018')}
        >
          <CurrentIcon className="h-4 w-4" />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="min-w-40">
        {OPTIONS.map(({ value, labelKey, icon: Icon }) => (
          <DropdownMenuItem key={value} onClick={() => setPreference(value)}>
            <Icon className="h-3.5 w-3.5" />
            <span className="flex-1">{t(labelKey)}</span>
            {preference === value && <Check className="h-3.5 w-3.5 text-brand" />}
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
