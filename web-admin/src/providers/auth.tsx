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
  ADMIN_UNAUTHORIZED_EVENT,
  readStoredAdminAuth,
  type Schemas,
  type StoredAdminSession,
  writeStoredAdminAuth,
} from '@/api/client';

interface AdminAuthContextValue {
  session: StoredAdminSession | null;
  isAuthenticated: boolean;
  setAdminAuth: (auth: Schemas['AuthDataResponse'], email: string) => void;
  logout: () => void;
}

const AdminAuthContext = createContext<AdminAuthContextValue | null>(null);

export function AdminAuthProvider({ children }: { children: ReactNode }) {
  const [session, setSession] = useState<StoredAdminSession | null>(readStoredAdminAuth);
  const queryClient = useQueryClient();

  const setAdminAuth = useCallback((auth: Schemas['AuthDataResponse'], email: string) => {
    const next: StoredAdminSession = {
      token: auth.token,
      authData: auth.auth_data,
      email,
    };
    writeStoredAdminAuth(next);
    setSession(next);
  }, []);

  const logout = useCallback(() => {
    writeStoredAdminAuth(null);
    setSession(null);
    queryClient.clear();
  }, [queryClient]);

  useEffect(() => {
    const handleUnauthorized = () => {
      setSession(null);
      queryClient.clear();
    };
    window.addEventListener(ADMIN_UNAUTHORIZED_EVENT, handleUnauthorized);
    return () => window.removeEventListener(ADMIN_UNAUTHORIZED_EVENT, handleUnauthorized);
  }, [queryClient]);

  const value = useMemo<AdminAuthContextValue>(
    () => ({
      session,
      isAuthenticated: Boolean(session?.authData),
      setAdminAuth,
      logout,
    }),
    [session, setAdminAuth, logout],
  );

  return <AdminAuthContext.Provider value={value}>{children}</AdminAuthContext.Provider>;
}

export function useAdminAuth(): AdminAuthContextValue {
  const ctx = useContext(AdminAuthContext);
  if (!ctx) throw new Error('useAdminAuth must be used within AdminAuthProvider');
  return ctx;
}
