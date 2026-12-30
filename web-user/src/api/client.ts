import createClient, { type Middleware } from 'openapi-fetch';
import type { components, paths } from './schema';

export type Schemas = components['schemas'];

export const AUTH_STORAGE_KEY = 'xboard_user_auth';
export const UNAUTHORIZED_EVENT = 'xboard:unauthorized';

export interface StoredAuthSession {
  // M07: the subscription token is deliberately NOT persisted (it was
  // stored but never read); only the session credential is kept.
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
      typeof parsed.authData === 'string'
    ) {
      const isAdmin = 'isAdmin' in parsed && parsed.isAdmin === true;
      const session = { authData: parsed.authData, isAdmin };
      // Migrate legacy stored shape: strip the persisted subscription token.
      if ('token' in parsed) writeStoredAuth(session);
      return session;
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
  /** Stable backend error code (envelope `code`), when present. */
  public readonly code: number | null;

  constructor(message: string, status = 400, code: number | null = null) {
    super(message);
    this.name = 'ApiRequestError';
    this.status = status;
    this.code = code;
  }
}

export function extractErrorCode(payload: unknown): number | null {
  if (typeof payload === 'object' && payload !== null && 'code' in payload) {
    const code = (payload as { code?: unknown }).code;
    if (typeof code === 'number' && Number.isFinite(code)) return code;
  }
  return null;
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
    // Round-5 U7: 401 only clears the session on protected user
    // endpoints; a failed login/magic attempt must not log out an
    // existing session.
    let sessionInvalid = response.status === 401 && isProtectedUserEndpoint;
    if (response.status === 403 && isProtectedUserEndpoint && readStoredAuth()) {
      // Only an auth-invalid 403 (code 403000, or a legacy backend with
      // no code) ends the session. IP bans (403001), banned accounts
      // (403002) and disabled features (403003) must not log the user out.
      try {
        const payload: unknown = await response.clone().json();
        const code = extractErrorCode(payload);
        sessionInvalid = code === null || code === 403000;
      } catch {
        sessionInvalid = true;
      }
    }
    if (sessionInvalid) {
      writeStoredAuth(null);
      window.dispatchEvent(new CustomEvent(UNAUTHORIZED_EVENT));
    }
    return response;
  },
};

const API_TIMEOUT_MS = 30_000;

function fetchWithTimeout(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
  const controller = new AbortController();
  const timer = window.setTimeout(() => controller.abort(), API_TIMEOUT_MS);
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
  code?: number | null;
}

const INTERNAL_DETAIL_RE =
  /stripe|alipay|epay|btcpay|coinbase|coinpayments|mgate|paypal|app_url|bot token|private key|secret|webhook|trusted_proxies|secure_path|server_token|not configured|未配置|请联系管理员|管理员设置|支付宝|微信支付|支付网关|支付二维码|支付平台|网关|\/api\/v[12]\/|https?:\/\//i;

export function extractErrorMessage(errPayload: unknown, fallback = 'Request failed, please try again later'): string {
  if (typeof errPayload === 'object' && errPayload !== null && 'message' in errPayload) {
    const msg = errPayload.message;
    if (typeof msg === 'string' && msg.trim().length > 0) {
      // M01 defence-in-depth (server already fuzzes): never surface
      // internal details / payment module names to the user.
      if (INTERNAL_DETAIL_RE.test(msg) || /[a-z]+_[a-z_]+/.test(msg)) return fallback;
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
      extractErrorCode(result.error ?? result.data),
    );
  }
  const body = result.data;
  if (!body || body.status === 'fail' || body.data === undefined || body.data === null) {
    // R7/C2-M3: 200+fail goes through the same internal-detail filter.
    throw new ApiRequestError(extractErrorMessage(body), result.response.status, extractErrorCode(body));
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
      extractErrorCode(result.error ?? result.data),
    );
  }
  return result.data;
}
