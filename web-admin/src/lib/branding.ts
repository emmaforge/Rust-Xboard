import { cacheBranding as save } from '../../../web-shared/branding';
export { cachedBranding } from '../../../web-shared/branding';

export function cacheBranding(appName?: string | null, logo?: string | null) {
  save(appName, logo, ' Admin');
}
