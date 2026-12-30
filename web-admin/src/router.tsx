import {
  createRootRoute,
  createRoute,
  createRouter,
  lazyRouteComponent,
  Link,
  Outlet,
  redirect,
  useNavigate,
} from '@tanstack/react-router';
import { Suspense, useEffect } from 'react';
import { readStoredAdminAuth } from '@/api/client';
import { AdminShell } from '@/components/layout/AdminShell';
import { RoutePending } from '@/components/layout/RoutePending';
import { useAdminAuth } from '@/providers/auth';

const rootRoute = createRootRoute({
  notFoundComponent: RouteNotFound,
  errorComponent: lazyRouteComponent(() =>
    Promise.resolve({ default: RouteError }),
  ),
  component: () => (
    <Suspense fallback={<RoutePending />}>
      <Outlet />
    </Suspense>
  ),
});

const indexRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/',
  beforeLoad: () => {
    const authed = Boolean(readStoredAdminAuth()?.authData);
    throw redirect({ to: authed ? '/dashboard' : '/login' });
  },
});

const loginRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/login',
  beforeLoad: () => {
    if (readStoredAdminAuth()?.authData) {
      throw redirect({ to: '/dashboard' });
    }
  },
  component: lazyRouteComponent(() => import('@/pages/LoginPage'), 'LoginPage'),
});

function ProtectedAdminLayout() {
  const { isAuthenticated } = useAdminAuth();
  const navigate = useNavigate();

  useEffect(() => {
    if (!isAuthenticated) {
      void navigate({ to: '/login' });
    }
  }, [isAuthenticated, navigate]);

  if (!isAuthenticated) return null;
  return <AdminShell />;
}

const adminLayoutRoute = createRoute({
  getParentRoute: () => rootRoute,
  id: 'admin',
  beforeLoad: () => {
    if (!readStoredAdminAuth()?.authData) {
      throw redirect({ to: '/login' });
    }
  },
  component: ProtectedAdminLayout,
});

const dashboardRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/dashboard',
  component: lazyRouteComponent(() => import('@/pages/DashboardPage'), 'DashboardPage'),
});

const nodesRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/nodes',
  component: lazyRouteComponent(() => import('@/pages/NodesPage'), 'NodesPage'),
});

const nodeGroupsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/nodes/groups',
  component: lazyRouteComponent(() => import('@/pages/NodeGroupsPage'), 'NodeGroupsPage'),
});

const nodeRoutesRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/nodes/routes',
  component: lazyRouteComponent(() => import('@/pages/NodeRoutesPage'), 'NodeRoutesPage'),
});

const nodeMachinesRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/nodes/machines',
  component: lazyRouteComponent(
    () => import('@/pages/NodeMachinesPage'),
    'NodeMachinesPage',
  ),
});

const plansRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/plans',
  component: lazyRouteComponent(() => import('@/pages/PlansPage'), 'PlansPage'),
});

const usersRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/users',
  component: lazyRouteComponent(() => import('@/pages/UsersPage'), 'UsersPage'),
});

const ordersRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/orders',
  component: lazyRouteComponent(() => import('@/pages/OrdersPage'), 'OrdersPage'),
});

const reconciliationRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/reconciliation',
  component: lazyRouteComponent(
    () => import('@/pages/ReconciliationPage'),
    'ReconciliationPage',
  ),
});

const marketingRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/marketing',
  component: lazyRouteComponent(() => import('@/pages/MarketingPage'), 'MarketingPage'),
});

const paymentsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/payments',
  component: lazyRouteComponent(() => import('@/pages/PaymentsPage'), 'PaymentsPage'),
});

const pluginsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/plugins',
  component: lazyRouteComponent(() => import('@/pages/PluginsPage'), 'PluginsPage'),
});

const ticketsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/tickets',
  component: lazyRouteComponent(() => import('@/pages/TicketsPage'), 'TicketsPage'),
});

const contentRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/content',
  component: lazyRouteComponent(() => import('@/pages/ContentPage'), 'ContentPage'),
});

const settingsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/settings',
  component: lazyRouteComponent(() => import('@/pages/SettingsPage'), 'SettingsPage'),
});

const themesRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/themes',
  component: lazyRouteComponent(() => import('@/pages/ThemesPage'), 'ThemesPage'),
});

const updatesRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/updates',
  component: lazyRouteComponent(() => import('@/pages/UpdatesPage'), 'UpdatesPage'),
});

const systemRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system',
  component: lazyRouteComponent(() => import('@/pages/SystemPage'), 'SystemPage'),
});

const systemLogsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system/logs',
  // Deep links (dashboard queue cards): `?tab=runs&success=true|false`
  // open the job-run tab with the success/failure filter preset.
  validateSearch: (search: Record<string, unknown>) => ({
    tab: typeof search.tab === 'string' ? search.tab : undefined,
    success:
      search.success === 'true' || search.success === true
        ? true
        : search.success === 'false' || search.success === false
          ? false
          : undefined,
  }),
  component: lazyRouteComponent(() => import('@/pages/SystemLogsPage'), 'SystemLogsPage'),
});

const loginLogsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system/login-logs',
  component: lazyRouteComponent(() => import('@/pages/LoginLogsPage'), 'LoginLogsPage'),
});

const mailLogsRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system/mail-logs',
  component: lazyRouteComponent(() => import('@/pages/MailLogsPage'), 'MailLogsPage'),
});

const subscribeGuardRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system/subscribe-guard',
  component: lazyRouteComponent(() => import('@/pages/SubscribeGuardPage'), 'SubscribeGuardPage'),
});

const subscribeRiskRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system/subscribe-risk',
  component: lazyRouteComponent(() => import('@/pages/SubscribeRiskPage'), 'SubscribeRiskPage'),
});

const ipBanRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system/ip-ban',
  component: lazyRouteComponent(() => import('@/pages/IpBanPage'), 'IpBanPage'),
});

const telegramSuiteRoute = createRoute({
  getParentRoute: () => adminLayoutRoute,
  path: '/system/telegram-suite',
  component: lazyRouteComponent(() => import('@/pages/TelegramSuitePage'), 'TelegramSuitePage'),
});

function RouteNotFound() {
  return (
    <div style={{ padding: '3rem 1.5rem', textAlign: 'center' }}>
      <h1 style={{ fontSize: '1.5rem', fontWeight: 700 }}>404</h1>
      <p>Page not found.</p>
      <Link to="/">Home</Link>
    </div>
  );
}

function RouteError({ error }: { error: unknown; reset: () => void }) {
  return (
    <div style={{ padding: '3rem 1.5rem', textAlign: 'center' }}>
      <h1 style={{ fontSize: '1.5rem', fontWeight: 700 }}>Something went wrong</h1>
      <p>{error instanceof Error ? error.message : String(error)}</p>
      <button type="button" onClick={() => window.location.reload()}>
        Reload
      </button>
    </div>
  );
}

const routeTree = rootRoute.addChildren([
  indexRoute,
  loginRoute,
  adminLayoutRoute.addChildren([
    dashboardRoute,
    nodesRoute,
    nodeGroupsRoute,
    nodeRoutesRoute,
    nodeMachinesRoute,
    plansRoute,
    usersRoute,
    ordersRoute,
    reconciliationRoute,
    marketingRoute,
    paymentsRoute,
    pluginsRoute,
    ticketsRoute,
    contentRoute,
    settingsRoute,
    themesRoute,
    updatesRoute,
    systemRoute,
    systemLogsRoute,
    loginLogsRoute,
    mailLogsRoute,
    subscribeGuardRoute,
    subscribeRiskRoute,
    ipBanRoute,
    telegramSuiteRoute,
  ]),
]);

const runtimeBasepath =
  typeof window !== 'undefined' && window.__XBOARD_SECURE_PATH__
    ? `/${window.__XBOARD_SECURE_PATH__.replace(/^\/+|\/+$/g, '')}`
    : '/';

export const router = createRouter({
  routeTree,
  basepath: runtimeBasepath,
  defaultPreload: 'intent',
});

declare module '@tanstack/react-router' {
  interface Register {
    router: typeof router;
  }
}
