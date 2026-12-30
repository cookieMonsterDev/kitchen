import type { CollectionEntry } from 'astro:content';
import { APPS, type App } from '@/lib/apps';
import { withBase } from '@/lib/site';

/** Its ID is `<app>/<section>/<page>`, the path of the file. */
export type DocsEntry = CollectionEntry<'docs'>;

export type DocsGroup = { label: string; entries: DocsEntry[] };

/** The sections an app can have, in the order of the sidebar. */
const SECTION_LABELS = new Map([
  ['start', 'Start'],
  ['guides', 'Guides'],
  ['providers', 'Providers'],
  ['clients', 'App code'],
  ['reference', 'Reference'],
  ['internals', 'Internals'],
]);

export function introductionHref(app: App): string {
  return withBase(`/docs/${app.id}/start/introduction/`);
}

export function hrefFor(entry: DocsEntry): string {
  return withBase(`/docs/${entry.id}/`);
}

export function markdownHref(entry: DocsEntry): string {
  return `${hrefFor(entry)}index.md`;
}

export function appOf(entry: DocsEntry): App {
  const [id] = entry.id.split('/');
  const app = APPS.find((candidate) => candidate.id === id);
  if (app == null) throw new Error(`${entry.id}: add the app "${id}" to src/lib/apps.ts`);
  return app;
}

export function sectionLabel(entry: DocsEntry): string {
  const label = SECTION_LABELS.get(sectionOf(entry));
  if (label == null) throw new Error(`${entry.id}: unknown section "${sectionOf(entry)}"`);
  return label;
}

/** The pages of one app by section, without the sections it does not have. */
export function groupDocs(entries: DocsEntry[], app: App): DocsGroup[] {
  const pages = entries.filter((entry) => appOf(entry).id === app.id);
  return [...SECTION_LABELS]
    .map(([section, label]) => ({
      label,
      entries: pages
        .filter((entry) => sectionOf(entry) === section)
        .sort((first, second) => first.data.order - second.data.order),
    }))
    .filter((group) => group.entries.length > 0);
}

/** The pages of one app in the order of the sidebar. */
export function pagesOf(entries: DocsEntry[], app: App): DocsEntry[] {
  return groupDocs(entries, app).flatMap((group) => group.entries);
}

/** The pages before and after one, within its app. */
export function neighbors(entries: DocsEntry[], entry: DocsEntry): { prev?: DocsEntry; next?: DocsEntry } {
  const pages = pagesOf(entries, appOf(entry));
  const index = pages.findIndex((page) => page.id === entry.id);
  return { prev: pages[index - 1], next: pages[index + 1] };
}

function sectionOf(entry: DocsEntry): string {
  return entry.id.split('/')[1] ?? '';
}
