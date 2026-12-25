/**
 * Random transport path that looks like an ordinary website route
 * (static assets / media / API), instead of an obvious `/ws` or `/xhttp`.
 *
 * Deliberately no file extension and no query string: an extension can make
 * a CDN apply cache-by-extension rules to the transport traffic, and a
 * query string is not handled uniformly by every client/core. The random
 * segment is 48 bits, so collisions between nodes are not a practical
 * concern; the path only has to match between node and client config.
 */

function randomInt(maxExclusive: number): number {
  const buf = new Uint32Array(1);
  window.crypto.getRandomValues(buf);
  return (buf[0] ?? 0) % maxExclusive;
}

function pick<T>(items: readonly T[]): T {
  return items[randomInt(items.length)] as T;
}

function hex(bytes: number): string {
  const buf = new Uint8Array(bytes);
  window.crypto.getRandomValues(buf);
  return Array.from(buf)
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('');
}

const ASSET_NAMES = [
  'main',
  'app',
  'vendor',
  'runtime',
  'common',
  'shared',
  'index',
  'bundle',
  'client',
  'layout',
  'theme',
  'module',
  'widget',
  'page',
] as const;

const SECTIONS = [
  'articles',
  'gallery',
  'products',
  'category',
  'detail',
  'feed',
  'news',
  'blog',
  'docs',
  'help',
  'about',
] as const;

const API_RESOURCES = [
  'feed',
  'content',
  'media',
  'articles',
  'products',
  'comments',
  'notifications',
  'session',
  'profile',
] as const;

/** Media directory paired with file names that belong in it. */
const MEDIA_KINDS = [
  ['images', ['cover', 'thumb', 'banner', 'photo']],
  ['photos', ['cover', 'thumb', 'photo', 'gallery']],
  ['videos', ['clip', 'preview', 'trailer', 'video']],
  ['audio', ['track', 'episode', 'audio']],
  ['files', ['file', 'attachment', 'download']],
  ['documents', ['file', 'document', 'attachment']],
] as const;

export function generateTransportPath(): string {
  const id = hex(6); // 12 hex chars, like a hashed asset name
  const short = id.slice(0, 8);
  const now = new Date();
  const yyyy = now.getFullYear();
  const mm = String(now.getMonth() + 1).padStart(2, '0');

  const patterns: Array<() => string> = [
    // /assets/a1b2c3d4e5f6
    () => `/assets/${id}`,
    // /assets/js/chunk-8f3a2c1d
    () => `/assets/${pick(['js', 'css'] as const)}/${pick(ASSET_NAMES)}-${short}`,
    // /assets/img/banner-8f3a2c1d
    () => `/assets/img/${pick(['cover', 'thumb', 'banner', 'photo'] as const)}-${short}`,
    // /assets/fonts/inter-8f3a2c1d
    () => `/assets/fonts/${pick(['inter', 'roboto', 'noto-sans', 'open-sans'] as const)}-${short}`,
    // /static/main-8f3a2c1d
    () => `/static/${pick(ASSET_NAMES)}-${short}`,
    // /static/js/vendor-8f3a2c1d
    () => `/static/${pick(['js', 'css'] as const)}/${pick(ASSET_NAMES)}-${short}`,
    // /api/v1/feed/a1b2c3d4e5f6
    () => `/api/${pick(['v1', 'v2'] as const)}/${pick(API_RESOURCES)}/${id}`,
    // /media/2026/01/8f3a2c1d
    () => `/media/${yyyy}/${mm}/${short}`,
    // /images/2026/01/cover-8f3a2c1d
    () => {
      const [kind, names] = pick(MEDIA_KINDS);
      return `/${kind}/${yyyy}/${mm}/${pick(names)}-${short}`;
    },
    // /content/articles/8f3a2c1d
    () => `/content/${pick(SECTIONS)}/${short}`,
    // /resources/app-8f3a2c1d
    () => `/resources/${pick(ASSET_NAMES)}-${short}`,
    // /cdn/assets/a1b2c3d4e5f6
    () => `/cdn/${pick(['assets', 'static', 'media'] as const)}/${id}`,
  ];

  return pick(patterns)();
}
