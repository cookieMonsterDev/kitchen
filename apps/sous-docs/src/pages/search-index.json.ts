import { getCollection, render } from 'astro:content';
import type { APIRoute } from 'astro';
import { APPS } from '@/lib/apps';
import { appOf, hrefFor, pagesOf, sectionLabel } from '@/lib/docs';
import { summarizeChartBlocks } from '@/lib/rehype-chart';
import type { SearchDoc } from '@/lib/search';

export const GET: APIRoute = async () => {
  const entries = await getCollection('docs');
  const pages = APPS.flatMap((app) => pagesOf(entries, app));
  const index: SearchDoc[] = await Promise.all(
    pages.map(async (entry) => {
      const app = appOf(entry);
      return {
        href: hrefFor(entry),
        app: app.id,
        appName: app.name,
        title: entry.data.title,
        description: entry.data.description,
        section: sectionLabel(entry),
        headings: (await render(entry)).headings.map(({ text, slug }) => ({ text, slug })),
        body: summarizeChartBlocks(entry.body ?? ''),
      };
    }),
  );
  return Response.json(index);
};
