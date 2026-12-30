import { CheckCircle2, Info, TriangleAlert, X, XCircle } from 'lucide-react';
import { t } from '@/i18n';
import {
  createContext,
  useEffect,
  type ReactNode,
  useCallback,
  useContext,
  useMemo,
  useState,
} from 'react';

export type ToastVariant = 'success' | 'error' | 'info' | 'warning';

interface ToastItem {
  id: number;
  message: string;
  variant: ToastVariant;
}

interface ToastContextValue {
  toast: (message: string, variant?: ToastVariant) => void;
  success: (message: string) => void;
  error: (message: string) => void;
  warning: (message: string) => void;
}

const ToastContext = createContext<ToastContextValue | null>(null);

let nextId = 1;

// Round-6 V5 (C-M3): module-level emitter so the global
// MutationCache onError (outside React) can toast.
type ToastListener = (message: string, variant: ToastVariant) => void;
const toastListeners = new Set<ToastListener>();
export function pushToast(message: string, variant: ToastVariant = 'error'): void {
  toastListeners.forEach((fn) => fn(message, variant));
}

export function ToastProvider({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<ToastItem[]>([]);

  const dismiss = useCallback((id: number) => {
    setItems((prev) => prev.filter((item) => item.id !== id));
  }, []);

  const toast = useCallback(
    (message: string, variant: ToastVariant = 'info') => {
      const id = nextId++;
      setItems((prev) => [...prev, { id, message, variant }]);
      window.setTimeout(() => dismiss(id), 3800);
    },
    [dismiss],
  );

  useEffect(() => {
    const listener: ToastListener = (message, variant) => toast(message, variant);
    toastListeners.add(listener);
    return () => {
      toastListeners.delete(listener);
    };
  }, [toast]);

  const success = useCallback((msg: string) => toast(msg, 'success'), [toast]);
  const error = useCallback((msg: string) => toast(msg, 'error'), [toast]);
  const warning = useCallback((msg: string) => toast(msg, 'warning'), [toast]);

  const value = useMemo(() => ({ toast, success, error, warning }), [toast, success, error, warning]);

  return (
    <ToastContext.Provider value={value}>
      {children}
      <div
        aria-live="polite"
        className="pointer-events-none fixed right-4 bottom-4 z-50 flex max-w-sm flex-col gap-2.5"
      >
        {items.map((item) => (
          <div
            key={item.id}
            className="pointer-events-auto flex items-start gap-3 rounded-xl border border-border bg-surface/95 backdrop-blur-md px-4 py-3 text-sm text-foreground shadow-[var(--shadow-elevated)] transition-opacity duration-180"
          >
            {item.variant === 'success' && (
              <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-success" />
            )}
            {item.variant === 'error' && (
              <XCircle className="mt-0.5 h-4 w-4 shrink-0 text-danger" />
            )}
            {item.variant === 'warning' && (
              <TriangleAlert className="mt-0.5 h-4 w-4 shrink-0 text-warning" />
            )}
            {item.variant === 'info' && (
              <Info className="mt-0.5 h-4 w-4 shrink-0 text-brand" />
            )}
            <span className="flex-1 leading-snug">{item.message}</span>
            <button
              type="button"
              onClick={() => dismiss(item.id)}
              className="rounded-md p-0.5 text-muted hover:bg-subtle hover:text-foreground transition-colors duration-150 cursor-pointer"
              aria-label={t('toast.k001')}
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        ))}
      </div>
    </ToastContext.Provider>
  );
}

export function useToast(): ToastContextValue {
  const ctx = useContext(ToastContext);
  if (!ctx) throw new Error('useToast must be used within ToastProvider');
  return ctx;
}
