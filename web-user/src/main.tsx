import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { RouterProvider } from '@tanstack/react-router';
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { ApiRequestError } from '@/api/client';
import { AuthProvider } from '@/providers/auth';
import { I18nProvider } from '@/providers/i18n';
import { ThemeProvider } from '@/providers/theme';
import { ToastProvider } from '@/providers/toast';
import { router } from '@/router';
import '@/index.css';

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      // 4xx client errors can never succeed on retry (e.g. a request the
      // backend rejects outright); retrying them only stretches the loading
      // spinner — with the default backoff the first retry waits ~1s. Only
      // retry once for 5xx / network failures.
      retry: (failureCount, error) => {
        if (error instanceof ApiRequestError && error.status < 500) {
          return false;
        }
        return failureCount < 1;
      },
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
    <QueryClientProvider client={queryClient}>
      <ThemeProvider>
        <I18nProvider>
          <ToastProvider>
            <AuthProvider>
              <RouterProvider router={router} />
            </AuthProvider>
          </ToastProvider>
        </I18nProvider>
      </ThemeProvider>
    </QueryClientProvider>
  </StrictMode>,
);
