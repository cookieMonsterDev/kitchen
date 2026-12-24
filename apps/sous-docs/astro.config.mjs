// @ts-check
import react from '@astrojs/react';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'astro/config';
import { APPS } from './src/lib/apps.ts';

const base = '/kitchen';

export default defineConfig({
  site: 'https://cookiemonsterdev.github.io',
  // GitHub Pages serves the site under the name of the repository. Local builds use the same path,
  // so a link without it fails here too.
  base,
  redirects: Object.fromEntries(APPS.map(({ id }) => [`/docs/${id}`, `${base}/docs/${id}/start/introduction/`])),
  markdown: {
    shikiConfig: { theme: 'gruvbox-dark-hard' },
  },
  integrations: [react()],
  vite: { plugins: [tailwindcss()] },
});
