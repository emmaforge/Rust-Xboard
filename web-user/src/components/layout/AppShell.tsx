import { useQuery } from '@tanstack/react-query';
import { Link, Outlet, useNavigate, useRouterState } from '@tanstack/react-router';
import {
  BookOpen,
  CreditCard,
  Gift,
  LayoutDashboard,
  Loader2,
  LogOut,
  Menu,
  MessageSquare,
  Receipt,
  Server,
  UserCog,
  Users,
  Wallet,
  X,
} from 'lucide-react';
import { Suspense, useEffect, useState } from 'react';
import { apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { formatCents } from '@/lib/format';
import { cacheBranding, cachedBranding } from '@/lib/branding';
import { cn } from '@/lib/utils';
import { useAuth } from '@/providers/auth';
import { useI18n } from '@/providers/i18n';
import { TopControls } from './TopControls';

function BrandLogo({ logo, appName }: { logo?: string | null; appName: string }) {
  // Site logo from the admin "站点基础" `logo` setting. Empty/absent =
  // no icon at all, only the site name text.
  const trimmed = logo?.trim();
  if (!trimmed || !(/^https:\/\//i.test(trimmed) || (trimmed.startsWith('/') && !trimmed.startsWith('//')))) {
    return null;
  }
  return (
    <img
      src={trimmed}
      referrerPolicy="no-referrer"
      alt={appName}
      className="h-8.5 w-8.5 shrink-0 rounded-xl object-contain"
      onError={(e) => {
        e.currentTarget.style.display = 'none';
      }}
    />
  );
}

export function AppShell() {
  const { t } = useI18n();
  const { logout } = useAuth();
  const navigate = useNavigate();
  const pathname = useRouterState({ select: (s) => s.location.pathname });
  const [mobileOpen, setMobileOpen] = useState(false);

  useEffect(() => {
    if (!mobileOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMobileOpen(false);
    };
    window.addEventListener('keydown', onKey);
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    return () => {
      window.removeEventListener('keydown', onKey);
      document.body.style.overflow = prevOverflow;
    };
  }, [mobileOpen]);

  const userQuery = useQuery({
    queryKey: ['user', 'info'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/info')),
    staleTime: 30_000,
  });

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  // Site name from the admin "站点基础" `app_name` setting; blank falls
  // back to the default brand so the sidebar never renders empty.
  const cached = cachedBranding();
  const brandName = commConfigQuery.data?.app_name?.trim()
    ? commConfigQuery.data.app_name
    : cached.app_name || (commConfigQuery.isLoading ? '' : 'Xboard');
  useEffect(()=>{ if(commConfigQuery.data) cacheBranding(commConfigQuery.data.app_name, commConfigQuery.data.logo); },[commConfigQuery.data]);
  // Site logo from the admin "站点基础" `logo` setting (same user comm
  // config as the site name). Empty/absent = no icon, name text only.
  const logoUrl = commConfigQuery.data?.logo?.trim()
    ? commConfigQuery.data.logo.trim()
    : cached.logo || null;

  const navGroups = [
    [
      { to: '/dashboard', label: t('nav.dashboard'), icon: LayoutDashboard },
      { to: '/plans', label: t('nav.plans'), icon: CreditCard },
      { to: '/nodes', label: t('nav.nodes'), icon: Server },
    ],
    [
      { to: '/orders', label: t('nav.orders'), icon: Receipt },
      { to: '/topup', label: t('topup.title'), icon: Wallet },
      { to: '/invites', label: t('nav.invites'), icon: Users },
      { to: '/gift-cards', label: t('nav.giftCards'), icon: Gift },
    ],
    [
      { to: '/tickets', label: t('nav.tickets'), icon: MessageSquare },
      { to: '/knowledge', label: t('nav.knowledge'), icon: BookOpen },
      { to: '/profile', label: t('nav.profile'), icon: UserCog },
    ],
  ] as const;

  const flatNavItems = navGroups.flat();

  const handleLogout = () => {
    logout();
    void navigate({ to: '/login' });
  };

  const isActivePath = (target: string) =>
    pathname === target || pathname.startsWith(`${target}/`);

  const activeNav = flatNavItems.find((item) => isActivePath(item.to));
  const userEmail = userQuery.data?.email ?? '';
  const avatarInitial = userEmail ? userEmail.charAt(0).toUpperCase() : 'U';

  const renderNavigation = (onNavigate?: () => void) => (
    <nav className="flex-1 overflow-y-auto px-3 py-4 space-y-4">
      {navGroups.map((group, groupIdx) => (
        <div
          key={group[0].to}
          className={cn('space-y-1', groupIdx > 0 && 'border-t border-border/65 pt-4')}
        >
          {group.map((item) => {
            const Icon = item.icon;
            const active = isActivePath(item.to);
            return (
              <Link
                key={item.to}
                to={item.to}
                onClick={onNavigate}
                className={cn(
                  'group relative flex items-center gap-3 rounded-xl px-3.5 py-2.5 text-sm font-medium transition-[background-color,color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)]',
                  active
                    ? 'bg-subtle text-foreground font-semibold shadow-[inset_0_0_0_0.5px_rgba(0,0,0,0.04)]'
                    : 'text-secondary hover:bg-subtle/80 hover:text-foreground',
                )}
              >
                <Icon
                  className={cn(
                    'h-4.5 w-4.5 shrink-0 transition-colors duration-180',
                    active ? 'text-brand' : 'text-muted group-hover:text-foreground',
                  )}
                />
                <span>{item.label}</span>
              </Link>
            );
          })}
        </div>
      ))}
    </nav>
  );

  return (
    <div className="min-h-dvh flex bg-background text-foreground">
      {/* Desktop Sidebar */}
      <aside className="hidden lg:sticky lg:top-0 lg:h-dvh lg:flex lg:w-64 lg:shrink-0 lg:flex-col border-e border-border/60 xb-glass">
        <div className="flex h-16 items-center gap-3 border-b border-border/75 px-5">
          <BrandLogo logo={logoUrl} appName={brandName} />
          <span className="font-display text-lg font-bold tracking-tight text-foreground">
            {brandName}
          </span>
        </div>

        {renderNavigation()}

        <div className="border-t border-border/75 p-3.5 space-y-2">
          {userQuery.data && (
            <Link
              to="/profile"
              className="flex items-center gap-3 rounded-xl bg-subtle/65 px-3 py-2.5 hover:bg-subtle transition-colors duration-150"
            >
              <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-brand/15 text-xs font-semibold text-brand">
                {avatarInitial}
              </div>
              <div className="min-w-0 flex-1">
                <p className="truncate text-xs font-medium text-foreground">{userEmail}</p>
                <p className="text-xs text-secondary tabular-nums">
                  {formatCents(userQuery.data.balance, currencySymbol)}
                </p>
              </div>
            </Link>
          )}
          <button
            type="button"
            onClick={handleLogout}
            className="flex w-full items-center gap-3 rounded-xl px-3.5 py-2 text-sm font-medium text-secondary hover:bg-danger/10 hover:text-danger transition-colors duration-150 cursor-pointer"
          >
            <LogOut className="h-4 w-4" />
            <span>{t('nav.logout')}</span>
          </button>
        </div>
      </aside>

      {/* Mobile Drawer */}
      {mobileOpen && (
        <div className="fixed inset-0 z-50 lg:hidden">
          <div
            className="fixed inset-0 xb-overlay bg-black/40 backdrop-blur-[2px]"
            onClick={() => setMobileOpen(false)}
          />
          <aside role="dialog" aria-modal="true" aria-label={brandName} className="fixed inset-y-0 start-0 z-50 flex w-72 max-w-[85dvw] flex-col border-e border-border/60 xb-glass xb-drawer-pop shadow-2xl">
            <div className="flex h-15 items-center justify-between border-b border-border px-4">
              <div className="flex items-center gap-2.5">
                <BrandLogo logo={logoUrl} appName={brandName} />
                <span className="font-display text-base font-bold">{brandName}</span>
              </div>
              <Button variant="ghost" size="icon" aria-label={t('common.close')} onClick={() => setMobileOpen(false)}>
                <X className="h-4 w-4" />
              </Button>
            </div>
            {renderNavigation(() => setMobileOpen(false))}
            <div className="border-t border-border p-3.5">
              <button
                type="button"
                onClick={handleLogout}
                className="flex w-full items-center gap-3 rounded-xl px-3.5 py-2.5 text-sm font-medium text-secondary hover:bg-danger/10 hover:text-danger transition-colors duration-150"
              >
                <LogOut className="h-4 w-4" />
                <span>{t('nav.logout')}</span>
              </button>
            </div>
          </aside>
        </div>
      )}

      {/* Main Content Area */}
      <div className="flex flex-1 flex-col min-w-0">
        <header className="sticky top-0 z-30 flex h-16 items-center justify-between border-b border-border/50 xb-glass px-4 sm:px-7">
          <div className="flex items-center gap-3">
            <Button
              variant="ghost"
              size="icon"
              className="lg:hidden"
              onClick={() => setMobileOpen(true)}
              aria-label={t('common.openNavigation')}
            >
              <Menu className="h-5 w-5" />
            </Button>
            <div className="flex items-center gap-2.5 lg:hidden">
              <BrandLogo logo={logoUrl} appName={brandName} />
              <span className="font-display text-base font-bold">{brandName}</span>
            </div>
            {activeNav && (
              <span className="hidden lg:inline-block text-sm font-semibold text-foreground">
                {activeNav.label}
              </span>
            )}
          </div>

          <div className="flex items-center gap-2.5">
            {userQuery.data && (
              <Link
                to="/invites"
                className="hidden sm:inline-flex items-center gap-2 rounded-xl border border-border/90 bg-subtle/60 px-3.5 py-1.5 text-xs font-medium text-foreground tabular-nums hover:border-brand/40 hover:bg-subtle transition-colors duration-150"
              >
                <Wallet className="h-3.5 w-3.5 text-brand" />
                <span className="text-secondary">{t('common.balance')}</span>
                <span className="font-semibold text-foreground">
                  {formatCents(userQuery.data.balance, currencySymbol)}
                </span>
              </Link>
            )}
            <TopControls />
          </div>
        </header>

        <main className="flex-1 mx-auto w-full max-w-[1600px] px-4 py-6 sm:px-8 sm:py-8">
          <Suspense
            fallback={
              <div className="flex justify-center py-16">
                <Loader2 className="h-5 w-5 animate-spin text-muted" />
              </div>
            }
          >
            <div className="xb-page"><Outlet /></div>
          </Suspense>
        </main>
      </div>
    </div>
  );
}
