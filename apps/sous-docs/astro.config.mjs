// @ts-check
import react from '@astrojs/react';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'astro/config';
import { APPS } from './src/lib/apps.ts';
import { CHART_LANGUAGE, markdownCharts } from './src/lib/rehype-chart.ts';

const base = '/kitchen';

export default defineConfig({
  site: 'https://cookiemonsterdev.github.io',
  // GitHub Pages serves the site under the name of the repository. Local builds use the same path,
  // so a link without it fails here too.
  base,
  redirects: Object.fromEntries(APPS.map(({ id }) => [`/docs/${id}`, `${base}/docs/${id}/start/introduction/`])),
  markdown: {
    shikiConfig: { theme: 'gruvbox-dark-hard' },
    // Chart blocks hold JSON for markdownCharts(), not code to highlight.
    syntaxHighlight: { type: 'shiki', excludeLangs: [CHART_LANGUAGE] },
  },
  integrations: [react(), markdownCharts()],
  vite: { plugins: [tailwindcss()] },
});
