import { Link, Outlet, useNavigate, useRouterState } from '@tanstack/react-router';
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
import { Suspense, useEffect, useState } from 'react';
import { apiClient, getSecurePath, unwrapEnvelope } from '@/api/client';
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
  const securePath = getSecurePath();
  const [drawer, setDrawer] = useState(false);
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});
  useEffect(() => {
    if (!drawer) return;
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') setDrawer(false); };
    document.addEventListener('keydown', onKey);
    const prev = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    return () => { document.removeEventListener('keydown', onKey); document.body.style.overflow = prev; };
  }, [drawer]);

  const siteNameQuery = useQuery({
    queryKey: ['admin', 'site-name'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/guest/comm/config')),
    staleTime: 300_000,
  });
  const siteName = siteNameQuery.data?.app_name?.trim()
    ? siteNameQuery.data.app_name
    : cachedBranding().app_name || (siteNameQuery.isLoading ? '' : 'Xboard');
  if (siteNameQuery.data?.app_name?.trim()) cacheBranding(siteNameQuery.data.app_name, siteNameQuery.data.logo);
  const brandName = siteName ? `${siteName} Admin` : '';
  const logoRaw = siteNameQuery.data?.logo?.trim() ?? '';
  const logoUrl = isSafeImageUrl(logoRaw) ? logoRaw : null;

  const isActive = (target: string) => {
    const cleanPath = pathname.replace(new RegExp(`^/${securePath}`), '') || '/';
    if (target === '/nodes') return cleanPath === '/nodes';
    if (target === '/system') return cleanPath === '/system';
    return cleanPath === target || cleanPath.startsWith(`${target}/`);
  };
  const handleLogout = () => { logout(); void navigate({ to: '/login' }); };
  const adminInitial = session?.email ? session.email.charAt(0).toUpperCase() : 'A';
  const activeGroup = NAV_GROUPS.find((g) => g.items.some((i) => isActive(i.to))) ?? NAV_GROUPS[0];
  const activeItem = activeGroup.items.find((i) => isActive(i.to)) ?? activeGroup.items[0];

  const sidebar = (
    <div className="flex h-full flex-col">
      <div className="px-6 pb-5 pt-7">
        <div className="flex items-center gap-3">
          {logoUrl && <img src={logoUrl} alt={siteName} className="h-11 w-11 shrink-0 rounded-xl object-contain" onError={(e)=>{e.currentTarget.style.display='none';}} />}
          <div className="min-w-0">
            <div className="truncate font-display text-[20px] font-bold leading-tight tracking-tight text-ink-fg">{brandName}</div>
          </div>
          <button type="button" aria-label={t('common.close')} onClick={()=>setDrawer(false)} className="ml-auto flex h-11 w-11 items-center justify-center rounded-full text-ink-fg hover:bg-white/10 lg:hidden cursor-pointer"><X className="h-5 w-5"/></button>
        </div>
      </div>
      <nav className="xb-sidebar-nav flex-1 overflow-y-auto px-4 pb-6" aria-label={activeGroup.label ? t(activeGroup.label) : t(activeItem.label)}>
        {NAV_GROUPS.map((group) => {
          const groupKey = group.label ?? group.items[0].to;
          const isCollapsed = !!group.label && collapsed[groupKey] && !group.items.some((i)=>isActive(i.to));
          return (
            <section key={groupKey} className="mt-7 first:mt-1">
              {group.label && (
              <button type="button" onClick={()=>setCollapsed(c=>({...c,[groupKey]:!c[groupKey]}))}
                className="flex h-12 w-full items-center justify-between px-3 text-left cursor-pointer" aria-expanded={!isCollapsed}>
                <span className="text-[20px] font-extrabold tracking-wide text-ink-fg">{t(group.label)}</span>
                <ChevronDown className={cn('h-4 w-4 text-ink-muted transition-transform duration-200', isCollapsed && '-rotate-90')} />
              </button>
              )}
              {!isCollapsed && (
                <div className="mt-1 space-y-1">
                  {group.items.map((item) => {
                    const Icon = item.icon; const active = isActive(item.to);
                    return (
                      <Link key={item.to} to={item.to} onClick={()=>setDrawer(false)} aria-current={active?'page':undefined}
                        className={cn('flex h-11 items-center gap-3 rounded-xl px-3 text-[15px] transition-colors duration-150', item.to === '/dashboard' && 'h-12 text-[20px] font-extrabold tracking-wide',
                          active ? 'bg-ink-fg font-bold text-ink' : 'font-medium text-ink-fg/80 hover:bg-white/8 hover:text-white')}>
                        <Icon className={cn('h-5 w-5 shrink-0', active ? 'text-brand-deep' : 'text-ink-muted')} strokeWidth={1.9} />
                        <span className="truncate">{t(item.label)}</span>
                        {active && <span className="ml-auto h-2 w-2 shrink-0 rounded-full bg-brand-deep" />}
                      </Link>
                    );
                  })}
                </div>
              )}
            </section>
          );
        })}
      </nav>
      <div className="border-t border-white/12 px-6 py-5">
        {session?.email && (
          <div className="mb-4 flex items-center gap-3">
            <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-full bg-brand text-[15px] font-bold text-brand-fg">{adminInitial}</div>
            <div className="min-w-0">
              <div className="truncate text-[15px] font-semibold leading-tight text-ink-fg">{session.email}</div>
              <div className="text-[13px] text-ink-muted">{t('shell.k019')}</div>
            </div>
          </div>
        )}
        <button type="button" onClick={handleLogout} className="flex h-11 w-full items-center justify-center gap-2 rounded-xl border border-white/25 text-[15px] font-semibold text-ink-fg transition-colors hover:bg-white/10 cursor-pointer">
          <LogOut className="h-4 w-4" />{t('shell.k016')}
        </button>
      </div>
    </div>
  );

  return (
    <div className="min-h-dvh text-foreground lg:flex">
      <aside className="xb-sidebar sticky top-0 hidden h-dvh w-[272px] shrink-0 lg:block">{sidebar}</aside>
      {drawer && (
        <div className="fixed inset-0 z-50 lg:hidden">
          <button type="button" aria-label={t('common.close')} className="xb-overlay absolute inset-0 bg-black/50 cursor-pointer" onClick={()=>setDrawer(false)} />
          <aside className="xb-sidebar xb-drawer-pop absolute inset-y-0 left-0 w-[min(320px,88vw)] shadow-2xl">{sidebar}</aside>
        </div>
      )}
      <div className="min-w-0 flex-1">
        <header className="xb-glass sticky top-0 z-30 border-b border-border">
          <div className="mx-auto flex h-16 w-full max-w-[1760px] items-center gap-3 px-4 sm:px-8">
            <button type="button" aria-label={t('common.menu')} onClick={()=>setDrawer(true)} className="flex h-11 w-11 items-center justify-center rounded-full hover:bg-subtle lg:hidden cursor-pointer"><Menu className="h-5 w-5"/></button>
            <div className="flex min-w-0 items-baseline gap-2.5">
              {activeGroup.label && <span className="hidden text-[15px] font-semibold text-secondary sm:inline">{t(activeGroup.label)}</span>}
              {activeGroup.label && <span className="hidden text-secondary sm:inline">/</span>}
              <span className="truncate text-[17px] font-bold">{t(activeItem.label)}</span>
            </div>
            <div className="ml-auto flex shrink-0 items-center gap-2.5">
              <LanguageSwitcher /><ThemeToggle />
            </div>
          </div>
        </header>
        <main className="mx-auto w-full max-w-[1760px] px-4 py-7 sm:px-8 sm:py-9">
          <Suspense fallback={<div className="flex justify-center py-16"><Loader2 className="h-5 w-5 animate-spin text-muted" /></div>}>
            <div key={pathname} className="xb-page"><Outlet /></div>
          </Suspense>
        </main>
      </div>
    </div>
  );
}
