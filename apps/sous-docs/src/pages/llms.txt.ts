import { getCollection } from 'astro:content';
import type { APIRoute } from 'astro';
import { APPS } from '@/lib/apps';
import { markdownHref, pagesOf } from '@/lib/docs';
import { absoluteUrl, versionOf } from '@/lib/site';

export const GET: APIRoute = async () => {
  const entries = await getCollection('docs');
  const lines = ['# Kitchen', '', '> Self-hosted Rust services to cut costs on SaaS.'];
  for (const app of APPS) {
    lines.push('', `## ${app.name} (${app.id} ${versionOf(app)})`, '', app.description, '');
    for (const entry of pagesOf(entries, app)) {
      lines.push(`- [${entry.data.title}](${absoluteUrl(markdownHref(entry))}): ${entry.data.description}`);
    }
  }
  return new Response(`${lines.join('\n')}\n`, { headers: { 'Content-Type': 'text/plain; charset=utf-8' } });
};
