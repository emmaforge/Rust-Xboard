import { useQueryClient } from '@tanstack/react-query';
import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useMemo,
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
  const queryClient = useQueryClient();

  const setAuthFromResponse = useCallback((auth: Schemas['AuthDataResponse']) => {
    const next: StoredAuthSession = {
      token: auth.token,
      authData: auth.auth_data,
      isAdmin: auth.is_admin,
    };
    writeStoredAuth(next);
    setSession(next);
  }, []);

  const logout = useCallback(() => {
    writeStoredAuth(null);
    setSession(null);
    queryClient.clear();
  }, [queryClient]);

  useEffect(() => {
    const handleUnauthorized = () => {
      setSession(null);
      queryClient.clear();
    };
    window.addEventListener(UNAUTHORIZED_EVENT, handleUnauthorized);
    return () => window.removeEventListener(UNAUTHORIZED_EVENT, handleUnauthorized);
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
