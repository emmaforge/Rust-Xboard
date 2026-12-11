import type { ReactNode } from 'react';
import { LoginShell } from './LoginShell';

interface AuthShellProps {
  appName?: string;
  appDescription?: string | null;
  logo?: string | null;
  /// PC login-page background image URL from the
  /// `frontend_background_url` setting. Empty/absent means "use the
  /// mobile URL"; when both are empty the shell keeps its default
  /// solid appearance.
  background?: string | null;
  /// Mobile login-page background image URL from the
  /// `frontend_background_url_mobile` setting.
  backgroundMobile?: string | null;
  /// True while the guest config is still loading. While loading, the
  /// brand and footer render empty (no name at all) so the page never
  /// flashes the 'Xboard' fallback before the real values arrive.
  loading?: boolean;
  /// True once the guest config has loaded successfully. While the
  /// config is loading — or if the request failed — `background` is
  /// undefined, which means "not known yet", not "empty": the cache
  /// must not be cleared and no fallback decision may be taken yet.
  configReady?: boolean;
  children: ReactNode;
}

/// Thin alias over `LoginShell` (P3-M2): the register and
/// forgot-password pages share the login page's shell — same
/// background preload/cache/wait phase, same brand rule (blank while
/// loading, 'Xboard' only once loading finishes and the name is
/// genuinely empty), same footer rule (site description verbatim,
/// empty renders nothing). The old duplicate shell drifted on all
/// three (no preload/wait, immediate 'Xboard' brand, `© {year}
/// {brand}` footer fallback).
export function AuthShell({
  appName,
  appDescription,
  logo,
  background,
  backgroundMobile,
  loading,
  configReady,
  children,
}: AuthShellProps) {
  return (
    <LoginShell
      appName={appName}
      description={appDescription}
      logo={logo}
      background={background}
      backgroundMobile={backgroundMobile}
      loading={loading}
      configReady={configReady}
    >
      {children}
    </LoginShell>
  );
}
