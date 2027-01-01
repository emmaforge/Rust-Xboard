import { useCommConfig, useUserInfo } from '@/api/queries';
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
  PanelsTopLeft,
  UserCog,
  Users,
  Wallet,
  X,
} from 'lucide-react';
import { Suspense, useEffect } from 'react';
import { useMobileDrawer } from '../../../../web-shared/use-mobile-drawer';
import { Button } from '@/components/ui/button';
import { formatCents } from '@/lib/format';
import { cacheBranding, cachedBranding } from '@/lib/branding';
import { cn } from '@/lib/utils';
import { useAuth } from '@/providers/auth';
import { useI18n } from '@/providers/i18n';
import { TopControls } from './TopControls';

function BrandLogo({ logo }: { logo?: string | null }) {
  const trimmed = logo?.trim();
  const valid = trimmed && (/^https:\/\//i.test(trimmed) || (trimmed.startsWith('/') && !trimmed.startsWith('//')));
  return (
    <span className="relative grid size-8 shrink-0 place-items-center rounded-lg bg-brand-soft text-brand">
      <PanelsTopLeft className="size-4" aria-hidden="true" />
      {valid && <img
        src={trimmed}
        referrerPolicy="no-referrer"
        alt=""
        className="absolute inset-0 size-full rounded-lg bg-surface object-contain"
        onError={(e) => { e.currentTarget.hidden = true; }}
      />}
    </span>
  );
}

export function AppShell() {
  const { t } = useI18n();
  const { logout } = useAuth();
  const navigate = useNavigate();
  const pathname = useRouterState({ select: (s) => s.location.pathname });
  const { open: mobileOpen, setOpen: setMobileOpen, dialogRef, triggerRef } = useMobileDrawer();

  const userQuery = useUserInfo(30_000);

  const commConfigQuery = useCommConfig();

  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';
  const config = commConfigQuery.data;
  const brand = config ?? cachedBranding();
  const brandName = brand.app_name?.trim() || (commConfigQuery.isLoading ? '' : 'Xboard');
  const logoUrl = brand.logo?.trim() || null;
  useEffect(() => {
    if (config) cacheBranding(config.app_name, config.logo);
  }, [config]);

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
    <nav aria-label={t('common.openNavigation')} className="min-h-0 flex-1 space-y-3 overflow-y-auto overscroll-contain px-3 py-4">
      {navGroups.map((group, groupIdx) => (
        <div
          key={group[0].to}
          className={cn('space-y-0.5', groupIdx > 0 && 'border-t border-border pt-3')}
        >
          {group.map((item) => {
            const Icon = item.icon;
            const active = isActivePath(item.to);
            return (
              <Link
                key={item.to}
                to={item.to}
                onClick={onNavigate}
                aria-current={active ? 'page' : undefined}
                className={cn(
                  'group relative flex min-h-11 items-center gap-3 rounded-lg px-3 py-2 text-sm font-medium transition-colors lg:min-h-10',
                  active
                    ? 'bg-brand-soft text-foreground font-semibold'
                    : 'text-secondary hover:bg-subtle/80 hover:text-foreground',
                )}
              >
                <Icon
                  className={cn(
                    'h-4.5 w-4.5 shrink-0 transition-colors duration-180',
                    active ? 'text-brand' : 'text-muted group-hover:text-foreground',
                  )}
                />
                <span className="min-w-0">{item.label}</span>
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
      <aside className="hidden border-e border-border bg-surface lg:sticky lg:top-0 lg:flex lg:h-dvh lg:w-[218px] lg:shrink-0 lg:flex-col">
        <div className="flex h-14 shrink-0 items-center gap-2.5 border-b border-border px-4">
          <BrandLogo logo={logoUrl} />
          <span title={brandName} className="min-w-0 truncate font-display text-base font-bold tracking-tight text-foreground">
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
            aria-hidden="true"
            className="fixed inset-0 xb-overlay bg-black/45"
            onClick={() => setMobileOpen(false)}
          />
          <aside id="user-navigation" ref={dialogRef} tabIndex={-1} role="dialog" aria-modal="true" aria-label={t('common.openNavigation')} className="fixed inset-y-0 start-0 z-50 flex w-72 max-w-[85dvw] flex-col border-e border-border bg-surface xb-drawer-pop shadow-2xl">
            <div className="flex h-14 shrink-0 items-center justify-between gap-2 border-b border-border px-4">
              <div className="flex min-w-0 items-center gap-2.5">
                <BrandLogo logo={logoUrl} />
                <span title={brandName} className="min-w-0 truncate font-display text-base font-bold">{brandName}</span>
              </div>
              <Button variant="ghost" size="icon" className="size-11 shrink-0" aria-label={t('common.close')} onClick={() => setMobileOpen(false)}>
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
      <div className="flex flex-1 flex-col min-w-0" inert={mobileOpen || undefined}>
        <header className="sticky top-0 z-30 flex h-14 items-center justify-between gap-2 border-b border-border bg-surface px-3 sm:px-7">
          <div className="flex min-w-0 items-center gap-2 sm:gap-3">
            <button
              ref={triggerRef}
              type="button"
              className="grid size-11 shrink-0 cursor-pointer place-items-center rounded-lg text-secondary hover:bg-subtle hover:text-foreground lg:hidden"
              onClick={() => setMobileOpen(true)}
              aria-label={t('common.openNavigation')}
              aria-expanded={mobileOpen}
              aria-controls={mobileOpen ? 'user-navigation' : undefined}
            >
              <Menu className="h-5 w-5" />
            </button>
            <div className="flex min-w-0 items-center gap-2 lg:hidden">
              <BrandLogo logo={logoUrl} />
              <span title={brandName} className="min-w-0 truncate font-display text-sm font-bold">{brandName}</span>
            </div>
            {activeNav && (
              <span className="hidden lg:inline-block text-sm font-semibold text-foreground">
                {activeNav.label}
              </span>
            )}
          </div>

          <div className="flex shrink-0 items-center gap-2">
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

        <main className="flex-1 mx-auto w-full max-w-[1480px] px-4 py-5 sm:px-7 sm:py-7">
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
