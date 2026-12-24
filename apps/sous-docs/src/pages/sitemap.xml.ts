import { getCollection } from 'astro:content';
import type { APIRoute } from 'astro';
import { hrefFor } from '@/lib/docs';
import { absoluteUrl, withBase } from '@/lib/site';

export const GET: APIRoute = async () => {
  const paths = [withBase('/'), ...(await getCollection('docs')).map(hrefFor)];
  const urls = paths.map((path) => `  <url><loc>${absoluteUrl(path)}</loc></url>`);
  const body = `<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
${urls.join('\n')}
</urlset>
`;
  return new Response(body, { headers: { 'Content-Type': 'application/xml; charset=utf-8' } });
};
