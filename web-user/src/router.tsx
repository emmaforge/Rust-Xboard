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
import { readStoredAuth } from '@/api/client';
import { AppShell } from '@/components/layout/AppShell';
import { RoutePending } from '@/components/layout/RoutePending';
import { useAuth } from '@/providers/auth';
import { useI18n } from '@/providers/i18n';

function RootComponent() {
  // The static pre-React login background layer (index.html) exists
  // only to start the photo download during HTML parse; once React
  // has mounted, LoginShell owns the background (or the gradient).
  // Remove it on every route so it never lingers behind other pages.
  useEffect(() => {
    document.getElementById('login-bg-static')?.remove();
  }, []);
  return (
    <Suspense fallback={<RoutePending />}>
      <Outlet />
    </Suspense>
  );
}

const rootRoute = createRootRoute({
  notFoundComponent: RouteNotFound,
  errorComponent: lazyRouteComponent(() =>
    Promise.resolve({ default: RouteError }),
  ),
  component: RootComponent,
});

const indexRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/',
  beforeLoad: () => {
    const authed = Boolean(readStoredAuth()?.authData);
    throw redirect({ to: authed ? '/dashboard' : '/login' });
  },
});

const loginRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/login',
  beforeLoad: () => {
    const params = new URLSearchParams(window.location.search);
    if (!params.get('verify') && readStoredAuth()?.authData) {
      throw redirect({ to: '/dashboard' });
    }
  },
  component: lazyRouteComponent(() => import('@/pages/LoginPage'), 'LoginPage'),
});

const registerRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/register',
  beforeLoad: () => {
    if (readStoredAuth()?.authData) throw redirect({ to: '/dashboard' });
  },
  component: lazyRouteComponent(() => import('@/pages/RegisterPage'), 'RegisterPage'),
});

const forgotPasswordRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/forgot-password',
  beforeLoad: () => {
    if (readStoredAuth()?.authData) throw redirect({ to: '/dashboard' });
  },
  component: lazyRouteComponent(
    () => import('@/pages/ForgotPasswordPage'),
    'ForgotPasswordPage',
  ),
});

function ProtectedAppLayout() {
  const { isAuthenticated } = useAuth();
  const navigate = useNavigate();

  useEffect(() => {
    if (!isAuthenticated) {
      void navigate({ to: '/login', replace: true });
    }
  }, [isAuthenticated, navigate]);

  if (!isAuthenticated) {
    return null;
  }

  return <AppShell />;
}

const appLayoutRoute = createRoute({
  getParentRoute: () => rootRoute,
  id: 'app',
  beforeLoad: () => {
    if (!readStoredAuth()?.authData) {
      throw redirect({ to: '/login' });
    }
  },
  component: ProtectedAppLayout,
});

const dashboardRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/dashboard',
  component: lazyRouteComponent(() => import('@/pages/DashboardPage'), 'DashboardPage'),
});

const plansRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/plans',
  component: lazyRouteComponent(() => import('@/pages/PlansPage'), 'PlansPage'),
});

const ordersRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/orders',
  component: lazyRouteComponent(() => import('@/pages/OrdersPage'), 'OrdersPage'),
});

const topupRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/topup',
  component: lazyRouteComponent(() => import('@/pages/TopupPage'), 'TopupPage'),
});

const OrderDetailPage = lazyRouteComponent(
  () => import('@/pages/OrderDetailPage'),
  'OrderDetailPage',
);

function OrderDetailRouteView() {
  const { tradeNo } = orderDetailRoute.useParams();
  return <OrderDetailPage key={tradeNo} tradeNo={tradeNo} />;
}

const orderDetailRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/orders/$tradeNo',
  component: OrderDetailRouteView,
});

const nodesRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/nodes',
  component: lazyRouteComponent(() => import('@/pages/NodesPage'), 'NodesPage'),
});

const invitesRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/invites',
  component: lazyRouteComponent(() => import('@/pages/InvitesPage'), 'InvitesPage'),
});

const giftCardsRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/gift-cards',
  component: lazyRouteComponent(() => import('@/pages/GiftCardsPage'), 'GiftCardsPage'),
});

const ticketsRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/tickets',
  component: lazyRouteComponent(() => import('@/pages/TicketsPage'), 'TicketsPage'),
});

const TicketDetailPage = lazyRouteComponent(
  () => import('@/pages/TicketDetailPage'),
  'TicketDetailPage',
);

function TicketDetailRouteView() {
  const { ticketId } = ticketDetailRoute.useParams();
  const parsed = /^\d+$/.test(ticketId) ? Number.parseInt(ticketId, 10) : 0;
  return <TicketDetailPage key={ticketId} ticketId={parsed > 0 ? parsed : 0} />;
}

const ticketDetailRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/tickets/$ticketId',
  component: TicketDetailRouteView,
});

const knowledgeRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/knowledge',
  component: lazyRouteComponent(() => import('@/pages/KnowledgePage'), 'KnowledgePage'),
});

const profileRoute = createRoute({
  getParentRoute: () => appLayoutRoute,
  path: '/profile',
  component: lazyRouteComponent(() => import('@/pages/ProfilePage'), 'ProfilePage'),
});

function RouteNotFound() {
  const { t } = useI18n();
  return (
    <div style={{ padding: '3rem 1.5rem', textAlign: 'center' }}>
      <h1 style={{ fontSize: '1.5rem', fontWeight: 700 }}>404</h1>
      <p>{t('common.notFound')}</p>
      <Link to="/">{t('nav.dashboard')}</Link>
    </div>
  );
}

function RouteError({ error: _error }: { error: unknown; reset: () => void }) {
  const { t } = useI18n();
  return (
    <div style={{ padding: '3rem 1.5rem', textAlign: 'center' }}>
      <h1 style={{ fontSize: '1.5rem', fontWeight: 700 }}>{t('common.loadFailed')}</h1>
      <button type="button" onClick={() => window.location.reload()}>
        {t('common.refresh')}
      </button>
    </div>
  );
}

const routeTree = rootRoute.addChildren([
  indexRoute,
  loginRoute,
  registerRoute,
  forgotPasswordRoute,
  appLayoutRoute.addChildren([
    dashboardRoute,
    plansRoute,
    ordersRoute,
    topupRoute,
    orderDetailRoute,
    nodesRoute,
    invitesRoute,
    giftCardsRoute,
    ticketsRoute,
    ticketDetailRoute,
    knowledgeRoute,
    profileRoute,
  ]),
]);

export const router = createRouter({
  routeTree,
  defaultPreload: 'intent',
});

declare module '@tanstack/react-router' {
  interface Register {
    router: typeof router;
  }
}
