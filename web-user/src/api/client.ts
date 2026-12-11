import createClient, { type Middleware } from 'openapi-fetch';
import type { components, paths } from './schema';

export type Schemas = components['schemas'];

export const AUTH_STORAGE_KEY = 'xboard_user_auth';
export const UNAUTHORIZED_EVENT = 'xboard:unauthorized';

export interface StoredAuthSession {
  token: string;
  authData: string;
  isAdmin: boolean;
}

export function readStoredAuth(): StoredAuthSession | null {
  try {
    const raw = window.localStorage.getItem(AUTH_STORAGE_KEY);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (
      typeof parsed === 'object' &&
      parsed !== null &&
      'authData' in parsed &&
      'token' in parsed &&
      typeof parsed.authData === 'string' &&
      typeof parsed.token === 'string'
    ) {
      const isAdmin = 'isAdmin' in parsed && parsed.isAdmin === true;
      return {
        token: parsed.token,
        authData: parsed.authData,
        isAdmin,
      };
    }
    return null;
  } catch {
    return null;
  }
}

export function writeStoredAuth(session: StoredAuthSession | null): void {
  if (!session) {
    window.localStorage.removeItem(AUTH_STORAGE_KEY);
    return;
  }
  window.localStorage.setItem(AUTH_STORAGE_KEY, JSON.stringify(session));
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
    const session = readStoredAuth();
    if (session?.authData && !request.headers.has('Authorization')) {
      request.headers.set('Authorization', session.authData);
    }
    return request;
  },
  async onResponse({ request, response }) {
    const isProtectedUserEndpoint = /\/api\/v[12]\/user\//.test(request.url);
    if (response.status === 401 || (response.status === 403 && isProtectedUserEndpoint && readStoredAuth())) {
      writeStoredAuth(null);
      window.dispatchEvent(new CustomEvent(UNAUTHORIZED_EVENT));
    }
    return response;
  },
};

export const apiClient = createClient<paths>({
  baseUrl: import.meta.env.VITE_API_BASE_URL ?? '',
});

apiClient.use(authMiddleware);

interface EnvelopeLike<T> {
  status?: string;
  message?: string;
  data?: T | null;
}

function extractErrorMessage(errPayload: unknown, fallback = 'Request failed, please try again later'): string {
  if (typeof errPayload === 'object' && errPayload !== null && 'message' in errPayload) {
    const msg = errPayload.message;
    if (typeof msg === 'string' && msg.trim().length > 0) {
      return msg;
    }
  }
  return fallback;
}

/**
 * Unwraps a typed `openapi-fetch` `{ data, error, response }` result for `ApiEnvelope<T>` endpoints.
 */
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
      body?.message ?? 'Request failed, please try again later',
      result.response.status,
    );
  }
  return body.data;
}

/**
 * Unwraps a typed `openapi-fetch` result for raw JSON endpoints (`NoticeFetchResponse`, `PaymentPayResult`, etc.).
 */
export function unwrapRaw<T>(result: {
  data?: T;
  error?: unknown;
  response: Response;
}): T {
  if (result.error !== undefined || !result.response.ok || result.data === undefined) {
    throw new ApiRequestError(
      extractErrorMessage(result.error ?? result.data),
      result.response.status,
    );
  }
  return result.data;
}
