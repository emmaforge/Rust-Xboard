import { Loader2 } from 'lucide-react';

/** Full-screen fallback shown while a lazy route chunk loads. */
export function RoutePending() {
  return (
    <div className="flex min-h-dvh items-center justify-center bg-background text-foreground">
      <Loader2 className="h-6 w-6 animate-spin text-muted" />
    </div>
  );
}
