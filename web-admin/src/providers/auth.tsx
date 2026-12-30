import { useQueryClient } from '@tanstack/react-query';
import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useRef,
  useEffect,
  useMemo,
  useState,
} from 'react';
import {
  ADMIN_AUTH_STORAGE_KEY,
  ADMIN_SECURE_PATH_STORAGE_KEY,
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
  const sessionRef = useRef(session);
  sessionRef.current = session;
  const queryClient = useQueryClient();

  const setAdminAuth = useCallback((auth: Schemas['AuthDataResponse'], email: string) => {
    // Round-6 V7 (C-M9): never carry a previous session's cache
    // into a fresh login.
    queryClient.clear();
    const next: StoredAdminSession = {
      authData: auth.auth_data,
      email,
    };
    writeStoredAdminAuth(next);
    setSession(next);
  }, [queryClient]);

  const logout = useCallback(() => {
    const current = readStoredAdminAuth();
    if (current?.authData) {
      void fetch('/api/v1/passport/auth/logout', {
        method: 'POST',
        headers: { Authorization: current.authData },
        keepalive: true,
      }).catch(() => undefined);
    }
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
    // Round-6 V7 (C-M9): multi-tab session sync.
    const handleStorage = (e: StorageEvent) => {
      // C7-P2-3: secure_path changed in another tab -> reload on
      // the new entry path instead of 404ing on the old one.
      if (e.key === ADMIN_SECURE_PATH_STORAGE_KEY && e.newValue && e.newValue !== e.oldValue) {
        const seg = e.newValue.trim().replace(/^\/+|\/+$/g, '');
        if (seg) window.location.assign(`/${seg}/`);
        return;
      }
      if (e.key !== ADMIN_AUTH_STORAGE_KEY) return;
      const next = readStoredAdminAuth();
      // C15-P2-5 (`round15_identity_reload`): identity changed
      // in another tab -- reload so page drafts/editing state
      // from the previous account unmount instead of being
      // submitted under the new identity.
      if (next?.authData !== sessionRef.current?.authData) {
        window.location.reload();
        return;
      }
      setSession(next);
    };
    window.addEventListener('storage', handleStorage);
    return () => {
      window.removeEventListener(ADMIN_UNAUTHORIZED_EVENT, handleUnauthorized);
      window.removeEventListener('storage', handleStorage);
    };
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
