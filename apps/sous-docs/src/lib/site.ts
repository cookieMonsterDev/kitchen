import type { App } from '@/lib/apps';

export const REPOSITORY_URL = 'https://github.com/cookieMonsterDev/kitchen';

const cargoManifests: Record<string, string> = import.meta.glob('../../../*/Cargo.toml', {
  query: '?raw',
  import: 'default',
  eager: true,
});

/** Prefixes a path of the site with the `base` of astro.config.mjs. */
export function withBase(path: string): string {
  return `${import.meta.env.BASE_URL.replace(/\/$/, '')}${path}`;
}

export function absoluteUrl(path: string): string {
  return new URL(path, import.meta.env.SITE).href;
}

export function logoHref(app: App): string {
  return withBase(`/logos/${app.id}.svg`);
}

export function versionOf(app: App): string {
  const manifest = cargoManifests[`../../../${app.id}/Cargo.toml`] ?? '';
  const version = /^version = "([^"]+)"$/m.exec(manifest)?.[1];
  if (version == null) throw new Error(`apps/${app.id}/Cargo.toml has no version`);
  return version;
}
