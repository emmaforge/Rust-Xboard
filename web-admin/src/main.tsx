import { MutationCache, QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { RouterProvider } from '@tanstack/react-router';
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { AdminAuthProvider } from '@/providers/auth';
import { ThemeProvider } from '@/providers/theme';
import { ToastProvider, pushToast } from '@/providers/toast';
import { I18nProvider } from '@/i18n';
import { ApiRequestError } from '@/api/client';
import { t } from '@/i18n';
import { router } from '@/router';
import '@/index.css';

const queryClient = new QueryClient({
  // Round-6 V5 (C-M3): global mutation error toast for the many
  // mutations without their own onError; ones with a handler
  // keep sole ownership (no double toast).
  mutationCache: new MutationCache({
    onError: (error, _variables, _context, mutation) => {
      if (mutation.options.onError) return;
      pushToast(
        error instanceof ApiRequestError ? error.message : t('common.requestFailed'),
        'error',
      );
    },
  }),
  defaultOptions: {
    queries: {
      // L23: never retry 4xx (cannot succeed); one retry for 5xx/network.
      retry: (failureCount, error) =>
        !(error instanceof ApiRequestError && error.status < 500) && failureCount < 1,
      refetchOnWindowFocus: true, // R3 C-L6: catch up after hidden tab
    },
  },
});

const rootEl = document.getElementById('root');
if (!rootEl) {
  throw new Error('Root container #root not found');
}

createRoot(rootEl).render(
  <StrictMode>
    <I18nProvider>
      <QueryClientProvider client={queryClient}>
        <ThemeProvider>
          <ToastProvider>
            <AdminAuthProvider>
              <RouterProvider router={router} />
            </AdminAuthProvider>
          </ToastProvider>
        </ThemeProvider>
      </QueryClientProvider>
    </I18nProvider>
  </StrictMode>,
);
