import { useQueryClient } from '@tanstack/react-query';
import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import {
  readStoredAuth,
  type Schemas,
  type StoredAuthSession,
  UNAUTHORIZED_EVENT,
  writeStoredAuth,
} from '@/api/client';

interface AuthContextValue {
  session: StoredAuthSession | null;
  isAuthenticated: boolean;
  setAuthFromResponse: (auth: Schemas['AuthDataResponse']) => void;
  logout: () => void;
}

const AuthContext = createContext<AuthContextValue | null>(null);

export function AuthProvider({ children }: { children: ReactNode }) {
  const [session, setSession] = useState<StoredAuthSession | null>(readStoredAuth);
  const sessionRef = useRef(session);
  sessionRef.current = session;
  const queryClient = useQueryClient();

  const setAuthFromResponse = useCallback(
    (auth: Schemas['AuthDataResponse']) => {
      // Identity switch (magic link / register while logged in): drop
      // every cached query so the previous user's email, balance and
      // subscription link can never render under the new session.
      queryClient.clear();
      const next: StoredAuthSession = {
        authData: auth.auth_data,
        isAdmin: auth.is_admin,
      };
      writeStoredAuth(next);
      setSession(next);
    },
    [queryClient],
  );

  const logout = useCallback(() => {
    // M07: revoke the backend session first (fire-and-forget, keepalive
    // so it survives navigation), then clear local state.
    const current = readStoredAuth();
    if (current?.authData) {
      void fetch('/api/v1/passport/auth/logout', {
        method: 'POST',
        headers: { Authorization: current.authData },
        keepalive: true,
      }).catch(() => undefined);
    }
    writeStoredAuth(null);
    setSession(null);
    queryClient.clear();
    window.dispatchEvent(new CustomEvent('xboard:logout'));
  }, [queryClient]);

  useEffect(() => {
    const handleUnauthorized = () => {
      setSession(null);
      queryClient.clear();
    };
    window.addEventListener(UNAUTHORIZED_EVENT, handleUnauthorized);
    // Multi-tab sync: another tab logging in/out updates this one.
    const handleStorage = (e: StorageEvent) => {
      if (e.key !== null && e.key !== 'xboard_user_auth') return;
      const next = readStoredAuth();
      // C15-P2-5 (`round15_identity_reload`): reload on
      // cross-tab identity change; drafts must not carry over.
      if (sessionRef.current?.authData !== next?.authData) {
        window.location.reload();
        return;
      }
      setSession(next);
    };
    window.addEventListener('storage', handleStorage);
    return () => {
      window.removeEventListener(UNAUTHORIZED_EVENT, handleUnauthorized);
      window.removeEventListener('storage', handleStorage);
    };
  }, [queryClient]);

  const value = useMemo<AuthContextValue>(
    () => ({
      session,
      isAuthenticated: Boolean(session?.authData),
      setAuthFromResponse,
      logout,
    }),
    [session, setAuthFromResponse, logout],
  );

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

export function useAuth(): AuthContextValue {
  const ctx = useContext(AuthContext);
  if (!ctx) {
    throw new Error('useAuth must be used within AuthProvider');
  }
  return ctx;
}
