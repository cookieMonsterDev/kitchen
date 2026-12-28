import { appOf, hrefFor, type DocsEntry } from '@/lib/docs';
import { summarizeChartBlocks } from '@/lib/rehype-chart';
import { absoluteUrl, versionOf } from '@/lib/site';

/** The Markdown export of a page, for people and coding agents that read it outside of the site. */
export function markdownFor(entry: DocsEntry): string {
  const url = absoluteUrl(hrefFor(entry));
  const app = appOf(entry);
  return `# ${entry.data.title}

${entry.data.description}

App: ${app.id} ${versionOf(app)}
Page: ${url}

${resolveLinks(summarizeChartBlocks(entry.body ?? ''), url)}
`;
}

/** Links are relative to the page, not to its export, so they become absolute. */
function resolveLinks(body: string, pageUrl: string): string {
  const parts = body.split(/(^```[\s\S]*?^```$)/gm);
  const isCode = (index: number) => index % 2 === 1;
  return parts
    .map((part, index) => {
      if (isCode(index)) return part;
      return part.replace(/\]\(([^)\s]+)\)/g, (_link, target: string) => `](${new URL(target, pageUrl).href})`);
    })
    .join('');
}
