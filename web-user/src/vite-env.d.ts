/// <reference types="vite/client" />

interface Window {
  /**
   * Active theme bootstrap injected by the server into `index.html`
   * (WS3 Phase 1). `config` is the merged theme config
   * (`theme_{name}_config` over manifest defaults): `theme_color`,
   * `background_url`, `custom_html` (the last is injected server-side
   * before `</body>` and never read here).
   */
  __XBOARD_THEME__?: {
    name: string;
    config: Record<string, unknown>;
  };
}
