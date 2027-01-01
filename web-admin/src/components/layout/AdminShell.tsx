import { createLink, Outlet, useNavigate, useRouterState } from '@tanstack/react-router';
import { cacheBranding, cachedBranding } from '@/lib/branding';
import { useQuery } from '@tanstack/react-query';
import {
  Activity,
  Ban,
  BookOpen,
  Cpu,
  CreditCard,
  Download,
  Flame,
  Gift,
  GitBranch,
  KeyRound,
  LayoutDashboard,
  ChevronDown,
  Loader2,
  Menu,
  X,
  LogIn,
  LogOut,
  Mail,
  MessageSquare,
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
  Users,
} from 'lucide-react';
import { type ComponentPropsWithRef, Suspense, useEffect, useState } from 'react';
import { useMobileDrawer } from '../../../../web-shared/use-mobile-drawer';
import { apiClient, unwrapEnvelope } from '@/api/client';
import { LanguageSwitcher } from '@/components/LanguageSwitcher';
import { ThemeToggle } from '@/components/ThemeToggle';
import { t } from '@/i18n';
import { isSafeImageUrl } from '@/lib/safeUrl';
import { cn } from '@/lib/utils';
import { useAdminAuth } from '@/providers/auth';

interface NavGroup {
  label?: string;
  items: {
    to: string;
    label: string;
    icon: typeof LayoutDashboard;
  }[];
}

// The shell's heading and navigation use the same matched route. The link
// still handles routing and prefetch, but its separate match cannot mark a parent.
const NavLink = createLink(function NavAnchor({ current, ...props }: ComponentPropsWithRef<'a'> & { current: boolean }) {
  return <a {...props} aria-current={current ? 'page' : undefined} data-status={current ? 'active' : undefined} />;
});

// Labels hold i18n keys; resolve with t() at render time so switching
// language re-renders the nav.
const NAV_GROUPS: readonly NavGroup[] = [
  {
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
    label: 'shell.k025',
    items: [
      { to: '/plans', label: 'shell.k008', icon: Package },
      { to: '/users', label: 'users.k040', icon: Users },
    ],
  },
  {
    label: 'shell.k026',
    items: [
      { to: '/orders', label: 'shell.k009', icon: Receipt },
      { to: '/reconciliation', label: 'reconciliation.k001', icon: Scale },
      { to: '/marketing', label: 'shell.k010', icon: Gift },
      { to: '/payments', label: 'shell.k011', icon: CreditCard },
    ],
  },
  {
    label: 'shell.k027',
    items: [
      { to: '/tickets', label: 'shell.k013', icon: MessageSquare },
      { to: '/content', label: 'shell.k014', icon: BookOpen },
      { to: '/themes', label: 'themes.k008', icon: Palette },
      { to: '/system/telegram-suite', label: 'shell.k021', icon: Send },
    ],
  },
  {
    label: 'shell.k028',
    items: [
      { to: '/system/subscribe-guard', label: 'shell.k015', icon: ShieldAlert },
      { to: '/system/subscribe-risk', label: 'shell.k020', icon: Flame },
      { to: '/system/ip-ban', label: 'shell.k030', icon: Ban },
      { to: '/system/login-logs', label: 'loginLogs.k008', icon: LogIn },
    ],
  },
  {
    label: 'shell.k029',
    items: [
      { to: '/settings', label: 'settings.k010', icon: Settings },
      { to: '/plugins', label: 'plugins.k005', icon: Puzzle },
      { to: '/updates', label: 'updates.k013', icon: Download },
      { to: '/system', label: 'system.k006', icon: Activity },
      { to: '/system/logs', label: 'systemLogs.k006', icon: ScrollText },
      { to: '/system/mail-logs', label: 'mailLogs.k007', icon: Mail },
    ],
  },
] as const;

export function AdminShell() {
  const { session, logout } = useAdminAuth();
  const navigate = useNavigate();
  const pathname = useRouterState({ select: (s) => s.location.pathname });
  const routePath = useRouterState({ select: (s) => s.matches[s.matches.length - 1]?.fullPath });
  const { open: drawer, setOpen: setDrawer, dialogRef, triggerRef } = useMobileDrawer();
  // Collapsed nav groups (original Xboard style), remembered across visits.
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>(() => {
    try {
      const raw: unknown = JSON.parse(localStorage.getItem('admin-nav-collapsed') ?? '[]');
      return Array.isArray(raw)
        ? Object.fromEntries(raw.filter((k): k is string => typeof k === 'string').map((k) => [k, true]))
        : {};
    } catch {
      return {};
    }
  });
  const toggleGroup = (groupKey: string, isCollapsed: boolean) => {
    setCollapsed((prev) => {
      const next = { ...prev, [groupKey]: !isCollapsed };
      try {
        localStorage.setItem(
          'admin-nav-collapsed',
          JSON.stringify(Object.keys(next).filter((k) => next[k])),
        );
      } catch {
        // storage unavailable; collapse still works for this session
      }
      return next;
    });
  };

  const siteNameQuery = useQuery({
    queryKey: ['admin', 'site-name'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 300_000,
  });
  const config = siteNameQuery.data;
  const siteName = config
    ? config.app_name?.trim() || 'Xboard'
    : cachedBranding().app_name || (siteNameQuery.isLoading ? '' : 'Xboard');
  useEffect(() => {
    if (config) cacheBranding(config.app_name, config.logo);
  }, [config]);
  const brandName = siteName ? `${siteName} Admin` : '';
  const logoRaw = siteNameQuery.data?.logo?.trim() ?? '';
  const logoUrl = isSafeImageUrl(logoRaw) ? logoRaw : null;

  const handleLogout = () => { logout(); void navigate({ to: '/login' }); };
  const adminInitial = session?.email ? session.email.charAt(0).toUpperCase() : 'A';
  const activeGroup = NAV_GROUPS.find(group => group.items.some(item => item.to === routePath));
  const activeItem = activeGroup?.items.find(item => item.to === routePath);
  const pageLabel = t(activeItem?.label ?? 'shell.k002');

  // The group holding the current page is never left collapsed.
  useEffect(() => {
    if (activeGroup?.label && collapsed[activeGroup.label]) {
      toggleGroup(activeGroup.label, true);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [routePath]);

  const logo = (className: string) => logoUrl && (
    <img src={logoUrl} alt={siteName} referrerPolicy="no-referrer" className={className}
      onError={(e) => { e.currentTarget.style.display = 'none'; }} />
  );

  const sidebar = (mobile: boolean) => (
    <>
      {mobile ? (
        <div className="flex h-15 shrink-0 items-center justify-between border-b border-border px-4">
          <div className="flex min-w-0 items-center gap-2.5">
            {logo('h-8 w-8 shrink-0 rounded-lg object-contain')}
            <span className="truncate font-display text-sm font-bold">{brandName}</span>
          </div>
          <button type="button" aria-label={t('common.close')} onClick={() => setDrawer(false)}
            className="grid size-11 shrink-0 cursor-pointer place-items-center rounded-lg text-secondary hover:bg-subtle">
            <X className="size-4" />
          </button>
        </div>
      ) : (
        <div className="flex h-15.5 shrink-0 items-center gap-3 border-b border-border/75 px-5">
          {logo('h-8.5 w-8.5 shrink-0 rounded-xl object-contain')}
          <div className="min-w-0">
            <div className="truncate font-display text-sm font-bold leading-tight text-foreground">{brandName}</div>
          </div>
        </div>
      )}
      <nav className="min-h-0 flex-1 space-y-4 overflow-y-auto overscroll-contain px-3 py-4" aria-label={t('common.menu')}>
        {NAV_GROUPS.map((group) => {
          const groupKey = group.label ?? group.items[0].to;
          const panelId = `${mobile ? 'mobile' : 'desktop'}-${groupKey}`;
          const isCollapsed = !!group.label && !!collapsed[groupKey];
          return (
            <section key={groupKey}>
              {group.label && (
                <button type="button" onClick={() => toggleGroup(groupKey, isCollapsed)}
                  aria-expanded={!isCollapsed} aria-controls={panelId}
                  className="flex min-h-12 w-full cursor-pointer items-center justify-between rounded-lg px-3.5 py-1.5 text-left text-[20px] font-extrabold tracking-wide text-foreground transition-colors hover:text-brand">
                  <span>{t(group.label)}</span>
                  <ChevronDown className={cn('size-4 shrink-0 transition-transform duration-200', isCollapsed && '-rotate-90')} />
                </button>
              )}
              <div id={panelId} aria-hidden={isCollapsed}
                className={cn('grid transition-[grid-template-rows] duration-200 ease-out', isCollapsed ? 'grid-rows-[0fr]' : 'grid-rows-[1fr]')}>
                <div className={cn('min-h-0 overflow-hidden', isCollapsed && 'invisible')}>
                  <div className="space-y-1 pt-1">
                    {group.items.map(({ to, icon: Icon, label }) => {
                      const active = to === routePath;
                      return (
                        <NavLink key={to} to={to} onClick={() => setDrawer(false)} current={active}
                          activeOptions={{ exact: true }} activeProps={{}}
                          className={cn(
                            'group relative flex items-center gap-2.5 rounded-xl px-3.5 py-2 text-sm font-semibold text-foreground transition-colors duration-180',
                            to === '/dashboard' && 'h-12 text-[20px] font-extrabold tracking-wide',
                            active ? 'bg-subtle shadow-[inset_0_0_0_0.5px_rgba(0,0,0,0.04)]' : 'hover:bg-subtle/85',
                          )}>
                          <Icon className={cn('shrink-0 transition-colors duration-180', to === '/dashboard' ? 'size-5' : 'size-4',
                            active ? 'text-brand' : 'text-muted group-hover:text-foreground')} />
                          <span>{t(label)}</span>
                        </NavLink>
                      );
                    })}
                  </div>
                </div>
              </div>
            </section>
          );
        })}
      </nav>
      <div className="shrink-0 space-y-2 border-t border-border/75 p-3.5">
        {session?.email && (
          <div className="flex items-center gap-2.5 rounded-xl bg-subtle/65 px-3 py-2">
            <div className="grid size-7.5 shrink-0 place-items-center rounded-lg bg-brand/15 text-xs font-bold text-brand">{adminInitial}</div>
            <div className="min-w-0 flex-1">
              <div className="truncate text-xs font-medium text-foreground">{session.email}</div>
              <div className="text-[11px] text-muted">{t('shell.k019')}</div>
            </div>
          </div>
        )}
        <button type="button" onClick={handleLogout} className="flex w-full cursor-pointer items-center gap-2.5 rounded-xl px-3.5 py-2 text-sm font-semibold text-foreground transition-colors hover:bg-danger/10 hover:text-danger">
          <LogOut className="size-4" />{t('shell.k016')}
        </button>
      </div>
    </>
  );

  return (
    <div className="flex min-h-dvh bg-background text-foreground">
      <aside className="xb-sidebar xb-glass hidden shrink-0 flex-col border-r border-border/60 lg:sticky lg:top-0 lg:flex lg:h-dvh lg:w-64">{sidebar(false)}</aside>
      {drawer && (
        <div className="fixed inset-0 z-50 lg:hidden">
          <div aria-hidden="true" className="xb-overlay absolute inset-0 bg-black/40 backdrop-blur-[2px]" onClick={() => setDrawer(false)} />
          <aside id="admin-navigation" ref={dialogRef} tabIndex={-1} role="dialog" aria-modal="true" aria-label={t('common.menu')}
            className="xb-sidebar xb-glass xb-drawer-pop fixed inset-y-0 left-0 flex w-68 max-w-[85dvw] flex-col border-r border-border/60 shadow-2xl">
            {sidebar(true)}
          </aside>
        </div>
      )}
      <div className="flex min-w-0 flex-1 flex-col" inert={drawer || undefined}>
        <header className="xb-glass sticky top-0 z-30 flex h-15.5 shrink-0 items-center justify-between gap-2 border-b border-border/50 px-4 sm:px-7">
          <div className="flex min-w-0 items-center gap-2 lg:hidden">
            <button ref={triggerRef} type="button" aria-label={t('common.menu')} aria-expanded={drawer}
              aria-controls={drawer ? 'admin-navigation' : undefined} onClick={() => setDrawer(true)}
              className="grid size-10 shrink-0 cursor-pointer place-items-center rounded-lg text-secondary hover:bg-subtle">
              <Menu className="size-5" />
            </button>
            {logo('size-7 shrink-0 rounded-lg object-contain')}
            <span className="truncate font-display text-sm font-bold">{brandName}</span>
          </div>
          {activeItem && (
            <div className="hidden items-center gap-2 text-sm lg:flex">
              {activeGroup?.label && <span className="text-muted">{t(activeGroup.label)}</span>}
              {activeGroup?.label && <span className="text-muted">/</span>}
              <span className="font-semibold text-foreground">{pageLabel}</span>
            </div>
          )}
          <div className="flex shrink-0 items-center gap-2.5"><LanguageSwitcher /><ThemeToggle /></div>
        </header>
        <main className="mx-auto w-full max-w-[1920px] flex-1 px-4 py-6 sm:px-8 sm:py-7">
          <Suspense fallback={<div className="flex justify-center py-16"><Loader2 className="size-5 animate-spin text-muted" /></div>}>
            <div key={pathname} className="xb-page"><Outlet /></div>
          </Suspense>
        </main>
      </div>
    </div>
  );
}
