import createClient, { type Middleware } from 'openapi-fetch';
import type { components, paths } from './schema';
import { t } from '@/i18n';

export type Schemas = components['schemas'];

export const ADMIN_AUTH_STORAGE_KEY = 'xboard_admin_auth';
export const ADMIN_SECURE_PATH_STORAGE_KEY = 'xboard_admin_secure_path';
export const ADMIN_UNAUTHORIZED_EVENT = 'xboard:admin-unauthorized';

export interface StoredAdminSession {
  // M07: subscription token deliberately not persisted.
  authData: string;
  email: string;
}

export function getSecurePath(): string {
  if (typeof window !== 'undefined' && window.__XBOARD_SECURE_PATH__) {
    return window.__XBOARD_SECURE_PATH__;
  }
  try {
    const saved = window.localStorage.getItem(ADMIN_SECURE_PATH_STORAGE_KEY);
    if (saved && saved.trim().length > 0) {
      return saved.trim().replace(/^\/+|\/+$/g, '');
    }
  } catch {
    // ignore storage errors
  }
  return 'admin';
}

export function setSecurePath(nextPath: string): void {
  const cleaned = nextPath.trim().replace(/^\/+|\/+$/g, '');
  if (!cleaned) return;
  try {
    window.localStorage.setItem(ADMIN_SECURE_PATH_STORAGE_KEY, cleaned);
  } catch {
    // ignore
  }
}

export function adminPathParams(): { secure_path: string } {
  return { secure_path: getSecurePath() };
}

export function readStoredAdminAuth(): StoredAdminSession | null {
  try {
    const raw = window.localStorage.getItem(ADMIN_AUTH_STORAGE_KEY);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (
      typeof parsed === 'object' &&
      parsed !== null &&
      'authData' in parsed &&
      typeof parsed.authData === 'string'
    ) {
      const email =
        'email' in parsed && typeof parsed.email === 'string' ? parsed.email : 'admin';
      const session = { authData: parsed.authData, email };
      if ('token' in parsed) writeStoredAdminAuth(session);
      return session;
    }
    return null;
  } catch {
    return null;
  }
}

export function writeStoredAdminAuth(session: StoredAdminSession | null): void {
  if (!session) {
    window.localStorage.removeItem(ADMIN_AUTH_STORAGE_KEY);
    return;
  }
  window.localStorage.setItem(ADMIN_AUTH_STORAGE_KEY, JSON.stringify(session));
}

export class ApiRequestError extends Error {
  public readonly status: number;

  constructor(message: string, status = 400) {
    super(message);
    this.name = 'ApiRequestError';
    this.status = status;
  }
}

const authMiddleware: Middleware = {
  async onRequest({ request }) {
    const session = readStoredAdminAuth();
    if (session?.authData && !request.headers.has('Authorization')) {
      request.headers.set('Authorization', session.authData);
    }
    return request;
  },
  async onResponse({ request, response }) {
    // C7-P2-4: only admin API paths clear the session on 401 --
    // a failed login/guest call must not kill a live session.
    let isAdminPath = false;
    try {
      const pathname = new URL(request.url).pathname;
      isAdminPath = pathname.startsWith(`/api/v2/${encodeURIComponent(getSecurePath())}/`) ||
        pathname.startsWith(`/api/v2/${getSecurePath()}/`);
    } catch {
      isAdminPath = false;
    }
    let authFailure = response.status === 401 && isAdminPath;
    if (response.status === 403 && isAdminPath && readStoredAdminAuth()) {
      try {
        const body = (await response.clone().json()) as { code?: unknown };
        authFailure = body.code === 403000 || body.code === '403000';
      } catch {
        authFailure = false;
      }
    }
    if (authFailure) {
      writeStoredAdminAuth(null);
      window.dispatchEvent(new CustomEvent(ADMIN_UNAUTHORIZED_EVENT));
    }
    return response;
  },
};

// Round-6 V7 (C-M9): bounded requests, no infinite spinner.
// C7-P2-10: combine caller signal (react-query cancel) with the
// timeout instead of replacing it. Implemented with a manual
// AbortController (same as web-user) instead of AbortSignal.any /
// AbortSignal.timeout: AbortSignal.any only exists on Safari/iOS
// 17.4+, and on older Safari (e.g. iOS 17.1 / 16.x) calling it
// throws before the request is even sent, which broke every admin
// API call on those devices (site config load failed, brand fell
// back to "Xboard", login blocked).
export function fetchWithTimeout(
  input: RequestInfo | URL,
  init?: RequestInit,
  timeoutMs = 30_000,
): Promise<Response> {
  const controller = new AbortController();
  const timer = window.setTimeout(() => controller.abort(), timeoutMs);
  const callerSignal = init?.signal ?? (input instanceof Request ? input.signal : undefined);
  const onCallerAbort = () => controller.abort();
  if (callerSignal) {
    if (callerSignal.aborted) controller.abort();
    else callerSignal.addEventListener('abort', onCallerAbort, { once: true });
  }
  return fetch(input, { ...init, signal: controller.signal }).finally(() => {
    window.clearTimeout(timer);
    callerSignal?.removeEventListener('abort', onCallerAbort);
  });
}

export const apiClient = createClient<paths>({
  baseUrl: import.meta.env.VITE_API_BASE_URL ?? '',
  fetch: fetchWithTimeout,
});

apiClient.use(authMiddleware);

interface EnvelopeLike<T> {
  status?: string;
  message?: string;
  data?: T | null;
}

function extractErrorMessage(errPayload: unknown, fallback = t('common.requestFailed')): string {
  if (typeof errPayload === 'object' && errPayload !== null && 'message' in errPayload) {
    const msg = errPayload.message;
    if (typeof msg === 'string' && msg.trim().length > 0) {
      return msg;
    }
  }
  return fallback;
}

export function unwrapEnvelope<T>(result: {
  data?: EnvelopeLike<T>;
  error?: unknown;
  response: Response;
}): T {
  if (result.error !== undefined || !result.response.ok) {
    throw new ApiRequestError(
      extractErrorMessage(result.error ?? result.data),
      result.response.status,
    );
  }
  const body = result.data;
  if (!body || body.status === 'fail' || body.data === undefined || body.data === null) {
    throw new ApiRequestError(
      body?.message ?? t('common.requestFailed'),
      result.response.status,
    );
  }
  return body.data;
}

/**
 * Helper for admin endpoints that return CSV/TXT attachment text (e.g. `user/dumpCSV`, `gift-card/export-codes`).
 */
export async function fetchAdminAttachment(
  subPath: string,
  options: { method?: 'GET' | 'POST'; body?: unknown; query?: Record<string, string> } = {},
): Promise<string> {
  const baseUrl = import.meta.env.VITE_API_BASE_URL ?? '';
  const sp = encodeURIComponent(getSecurePath());
  const qs = options.query ? `?${new URLSearchParams(options.query).toString()}` : '';
  const url = `${baseUrl}/api/v2/${sp}/${subPath.replace(/^\/+/, '')}${qs}`;

  const headers = new Headers();
  const session = readStoredAdminAuth();
  if (session?.authData) {
    headers.set('Authorization', session.authData);
  }
  if (options.body !== undefined) {
    headers.set('Content-Type', 'application/json');
  }

  const res = await fetchWithTimeout(url, {
    method: options.method ?? 'POST',
    headers,
    body: options.body !== undefined ? JSON.stringify(options.body) : undefined,
  });

  const text = await res.text();
  // C7-P2-4: attachment path mirrors middleware auth handling.
  if (res.status === 401) {
    writeStoredAdminAuth(null);
    window.dispatchEvent(new CustomEvent(ADMIN_UNAUTHORIZED_EVENT));
  } else if (res.status === 403) {
    try {
      const parsed = JSON.parse(text) as { code?: unknown };
      if (parsed.code === 403000 || parsed.code === '403000') {
        writeStoredAdminAuth(null);
        window.dispatchEvent(new CustomEvent(ADMIN_UNAUTHORIZED_EVENT));
      }
    } catch {
      // not JSON -- business refusal, keep session
    }
  }
  if (!res.ok) {
    try {
      const parsed: unknown = JSON.parse(text);
      throw new ApiRequestError(extractErrorMessage(parsed), res.status);
    } catch (e) {
      if (e instanceof ApiRequestError) throw e;
      throw new ApiRequestError(text || t('common.exportFailed'), res.status);
    }
  }
  return text;
}
