import { Link, Outlet, useNavigate, useRouterState } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import {
  Activity,
  BookOpen,
  Cpu,
  CreditCard,
  Download,
  Flame,
  Gift,
  GitBranch,
  KeyRound,
  LayoutDashboard,
  Loader2,
  LogIn,
  LogOut,
  Mail,
  Menu,
  MessageSquare,
  Moon,
  Package,
  Palette,
  Puzzle,
  Receipt,
  Scale,
  ScrollText,
  Send,
  Server,
  Settings,
  ShieldAlert,
  Sun,
  Users,
  X,
} from 'lucide-react';
import { Suspense, useState } from 'react';
import { apiClient, getSecurePath, unwrapEnvelope } from '@/api/client';
import { LanguageSwitcher } from '@/components/LanguageSwitcher';
import { Button } from '@/components/ui/button';
import { t } from '@/i18n';
import { cn } from '@/lib/utils';
import { useAdminAuth } from '@/providers/auth';
import { useTheme } from '@/providers/theme';

interface NavGroup {
  label: string;
  items: {
    to: string;
    label: string;
    icon: typeof LayoutDashboard;
  }[];
}

// Labels hold i18n keys; resolve with t() at render time so switching
// language re-renders the nav.
const NAV_GROUPS: readonly NavGroup[] = [
  {
    label: 'shell.k001',
    items: [{ to: '/dashboard', label: 'shell.k002', icon: LayoutDashboard }],
  },
  {
    label: 'shell.k003',
    items: [
      { to: '/nodes', label: 'shell.k004', icon: Server },
      { to: '/nodes/groups', label: 'nodeGroups.k009', icon: KeyRound },
      { to: '/nodes/routes', label: 'shell.k005', icon: GitBranch },
      { to: '/nodes/machines', label: 'shell.k006', icon: Cpu },
    ],
  },
  {
    label: 'shell.k007',
    items: [
      { to: '/plans', label: 'shell.k008', icon: Package },
      { to: '/users', label: 'users.k040', icon: Users },
      { to: '/orders', label: 'shell.k009', icon: Receipt },
      { to: '/reconciliation', label: 'reconciliation.k001', icon: Scale },
      { to: '/marketing', label: 'shell.k010', icon: Gift },
      { to: '/payments', label: 'shell.k011', icon: CreditCard },
    ],
  },
  {
    label: 'shell.k012',
    items: [
      { to: '/tickets', label: 'shell.k013', icon: MessageSquare },
      { to: '/plugins', label: 'plugins.k005', icon: Puzzle },
      { to: '/content', label: 'shell.k014', icon: BookOpen },
      { to: '/themes', label: 'themes.k008', icon: Palette },
      { to: '/updates', label: 'updates.k013', icon: Download },
      { to: '/settings', label: 'settings.k010', icon: Settings },
      { to: '/system', label: 'system.k006', icon: Activity },
      { to: '/system/logs', label: 'systemLogs.k006', icon: ScrollText },
      { to: '/system/login-logs', label: 'loginLogs.k008', icon: LogIn },
      { to: '/system/mail-logs', label: 'mailLogs.k007', icon: Mail },
      { to: '/system/subscribe-guard', label: 'shell.k015', icon: ShieldAlert },
      { to: '/system/subscribe-risk', label: 'shell.k020', icon: Flame },
      { to: '/system/telegram-suite', label: 'shell.k021', icon: Send },
    ],
  },
] as const;

export function AdminShell() {
  const { session, logout } = useAdminAuth();
  const { theme, toggleTheme } = useTheme();
  const navigate = useNavigate();
  const pathname = useRouterState({ select: (s) => s.location.pathname });
  const [mobileOpen, setMobileOpen] = useState(false);

  const securePath = getSecurePath();

  // Brand follows the site name from admin "站点基础" app_name (same
  // source as the login page): "{site name} Admin". The "Admin" suffix
  // is fixed; only the site-name part follows the setting. While
  // loading, render blank so no hardcoded name flashes; only once
  // loaded and genuinely empty does the name fall back to 'Xboard'.
  const siteNameQuery = useQuery({
    queryKey: ['admin', 'site-name'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 300_000,
  });
  const siteName = siteNameQuery.isLoading
    ? ''
    : siteNameQuery.data?.app_name?.trim()
      ? siteNameQuery.data.app_name
      : 'Xboard';
  const brandName = siteName ? `${siteName} Admin` : '';
  // Site logo from the admin "站点基础" `logo` setting (same guest
  // config as the site name). Empty/absent = no logo — the sidebar shows
  // the name text only, with no placeholder icon.
  const logoUrl = siteNameQuery.data?.logo?.trim()
    ? siteNameQuery.data.logo.trim()
    : null;

  const isActive = (target: string) => {
    const cleanPath = pathname.replace(new RegExp(`^/${securePath}`), '') || '/';
    if (target === '/nodes') {
      return cleanPath === '/nodes';
    }
    if (target === '/system') {
      // /system/logs and /system/login-logs are separate nav entries.
      return cleanPath === '/system';
    }
    return cleanPath === target || cleanPath.startsWith(`${target}/`);
  };

  const activeEntry = (() => {
    for (const group of NAV_GROUPS) {
      for (const item of group.items) {
        if (isActive(item.to)) {
          return { groupLabel: t(group.label), itemLabel: t(item.label) };
        }
      }
    }
    return null;
  })();

  const handleLogout = () => {
    logout();
    void navigate({ to: '/login' });
  };

  const adminInitial = session?.email ? session.email.charAt(0).toUpperCase() : 'A';

  const renderNav = (onItemClick?: () => void) => (
    <nav className="flex-1 space-y-5 overflow-y-auto px-3 py-4">
      {NAV_GROUPS.map((group) => (
        <div key={group.label} className="space-y-1">
          <div className="px-3.5 pb-0.5 text-xs font-medium text-muted">
            {t(group.label)}
          </div>
          {group.items.map((item) => {
            const Icon = item.icon;
            const active = isActive(item.to);
            return (
              <Link
                key={item.to}
                to={item.to}
                onClick={onItemClick}
                className={cn(
                  'group relative flex items-center gap-2.5 rounded-xl px-3.5 py-2 text-sm font-semibold transition-[background-color,color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)]',
                  active
                    ? 'bg-brand-soft text-foreground'
                    : 'text-foreground hover:bg-subtle/85',
                )}
              >
                {active && (
                  <span className="absolute left-0 top-1/2 h-4.5 w-1 -translate-y-1/2 rounded-r-full bg-brand" />
                )}
                <Icon
                  className={cn(
                    'h-4 w-4 shrink-0 transition-colors duration-180',
                    active ? 'text-brand' : 'text-muted group-hover:text-foreground',
                  )}
                />
                <span>{t(item.label)}</span>
              </Link>
            );
          })}
        </div>
      ))}
    </nav>
  );

  // Shared sidebar footer: admin identity card + logout. Used by the desktop
  // sidebar and the mobile drawer so logout is reachable on small screens too.
  const renderSidebarFooter = (onLogoutClick?: () => void) => (
    <div className="border-t border-border/75 p-3.5 space-y-2">
      {session?.email && (
        <div className="flex items-center gap-2.5 rounded-xl bg-subtle/65 px-3 py-2">
          <div className="flex h-7.5 w-7.5 shrink-0 items-center justify-center rounded-lg bg-brand/15 text-xs font-bold text-brand">
            {adminInitial}
          </div>
          <div className="min-w-0 flex-1">
            <div className="truncate text-xs font-medium text-foreground">{session.email}</div>
            <div className="text-[11px] text-muted">{t('shell.k019')}</div>
          </div>
        </div>
      )}
      <button
        type="button"
        onClick={() => {
          handleLogout();
          onLogoutClick?.();
        }}
        className="flex w-full items-center gap-2.5 rounded-xl px-3.5 py-2 text-sm font-semibold text-foreground hover:bg-danger/10 hover:text-danger transition-colors duration-150 cursor-pointer"
      >
        <LogOut className="h-4 w-4" />
        <span>{t('shell.k016')}</span>
      </button>
    </div>
  );

  return (
    <div className="min-h-dvh flex bg-background text-foreground">
      {/* Desktop Sidebar */}
      <aside className="hidden lg:sticky lg:top-0 lg:h-dvh lg:flex lg:w-64 lg:shrink-0 lg:flex-col border-r border-border/85 bg-surface/92 backdrop-blur-md">
        <div className="flex h-15.5 items-center gap-3 border-b border-border/75 px-5">
          {logoUrl && (
            <img
              src={logoUrl}
              alt={siteName}
              className="h-8.5 w-8.5 shrink-0 rounded-xl object-contain"
              onError={(e) => {
                e.currentTarget.style.display = 'none';
              }}
            />
          )}
          <div className="min-w-0">
            <div className="font-[var(--font-display)] text-sm font-bold leading-tight text-foreground">
              {brandName}
            </div>
            <div className="truncate font-mono text-xs text-muted">/{securePath}</div>
          </div>
        </div>

        {renderNav()}

        {renderSidebarFooter()}
      </aside>

      {/* Mobile Drawer */}
      {mobileOpen && (
        <div className="fixed inset-0 z-50 lg:hidden">
          <div
            className="fixed inset-0 bg-slate-950/55 backdrop-blur-xs"
            onClick={() => setMobileOpen(false)}
          />
          <aside className="fixed inset-y-0 left-0 z-50 flex w-68 flex-col border-r border-border bg-surface shadow-2xl">
            <div className="flex h-15 items-center justify-between border-b border-border px-4">
              <div className="flex min-w-0 items-center gap-2.5">
                {logoUrl && (
                  <img
                    src={logoUrl}
                    alt={siteName}
                    className="h-8 w-8 shrink-0 rounded-lg object-contain"
                    onError={(e) => {
                      e.currentTarget.style.display = 'none';
                    }}
                  />
                )}
                <span className="truncate font-[var(--font-display)] text-sm font-bold">{brandName}</span>
              </div>
              <Button variant="ghost" size="icon" onClick={() => setMobileOpen(false)}>
                <X className="h-4 w-4" />
              </Button>
            </div>
            {renderNav(() => setMobileOpen(false))}
            {renderSidebarFooter(() => setMobileOpen(false))}
          </aside>
        </div>
      )}

      {/* Main Content */}
      <div className="flex flex-1 flex-col min-w-0">
        <header className="sticky top-0 z-30 flex h-15.5 items-center justify-between border-b border-border/75 bg-surface/80 backdrop-blur-md px-4 sm:px-7">
          <div className="flex items-center gap-3">
            <Button
              variant="ghost"
              size="icon"
              className="lg:hidden"
              onClick={() => setMobileOpen(true)}
              aria-label={t('shell.k017')}
            >
              <Menu className="h-5 w-5" />
            </Button>
            <span className="flex items-center gap-2 font-[var(--font-display)] text-sm font-bold lg:hidden">
              {logoUrl && (
                <img
                  src={logoUrl}
                  alt={siteName}
                  className="h-7 w-7 shrink-0 rounded-lg object-contain"
                  onError={(e) => {
                    e.currentTarget.style.display = 'none';
                  }}
                />
              )}
              {brandName}
            </span>
            {activeEntry && (
              <div className="hidden lg:flex items-center gap-2 text-sm">
                <span className="text-muted">{activeEntry.groupLabel}</span>
                <span className="text-muted">/</span>
                <span className="font-semibold text-foreground">{activeEntry.itemLabel}</span>
              </div>
            )}
          </div>

          <div className="flex items-center gap-2.5">
            <span className="hidden sm:inline-flex items-center rounded-xl border border-border/90 bg-subtle/60 px-3 py-1 font-mono text-xs text-secondary">
              /api/v2/{securePath}
            </span>
            <LanguageSwitcher />
            <Button
              type="button"
              variant="outline"
              size="icon"
              onClick={toggleTheme}
              aria-label={t('shell.k018')}
            >
              {theme === 'dark' ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
            </Button>
          </div>
        </header>

        <main className="flex-1 mx-auto w-full max-w-7xl px-4 py-6 sm:px-7 sm:py-7">
          <Suspense
            fallback={
              <div className="flex justify-center py-16">
                <Loader2 className="h-5 w-5 animate-spin text-muted" />
              </div>
            }
          >
            <Outlet />
          </Suspense>
        </main>
      </div>
    </div>
  );
}
