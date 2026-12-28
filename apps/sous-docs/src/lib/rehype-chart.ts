import { createHash } from 'node:crypto';
import type { AstroIntegration } from 'astro';

/**
 * Fenced code blocks in this language hold an ApexCharts options object as strict JSON instead of code.
 * `astro.config.mjs` excludes it from syntax highlighting, so the block reaches the plugin as raw text.
 */
export const CHART_LANGUAGE = 'chart';

const CHART_CONTAINER_CLASS = 'chart-container';
const FORBIDDEN_KEYS = new Set(['__proto__', 'constructor', 'prototype', 'events']);

export interface HastElement {
  type: 'element';
  tagName: string;
  properties?: Record<string, unknown>;
  children?: unknown[];
  data?: { lang?: string };
}

/** The part of Sätteri's hast visitor context this plugin uses. */
export interface ChartVisitorContext {
  readonly fileURL: URL | undefined;
  textContent(node: HastElement): string;
}

function isElement(node: unknown, tagName: string): node is HastElement {
  if (typeof node !== 'object' || node === null) return false;
  const candidate = node as Partial<HastElement>;
  return candidate.type === 'element' && candidate.tagName === tagName;
}

function codeLanguage(code: HastElement): string | undefined {
  if (code.data?.lang) return code.data.lang;
  const classNames = code.properties?.className;
  if (!Array.isArray(classNames)) return undefined;
  const languageClass = classNames.find(
    (className): className is string => typeof className === 'string' && className.startsWith('language-'),
  );
  return languageClass?.slice('language-'.length);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function chartTitle(options: Record<string, unknown>): string | undefined {
  const title = options.title;
  if (!isRecord(title) || typeof title.text !== 'string' || title.text.trim() === '') return undefined;
  return title.text;
}

function chartLabel(options: Record<string, unknown>): string | undefined {
  const description = options.description;
  if (typeof description === 'string' && description.trim() !== '') return description.trim();
  return chartTitle(options);
}

/** Rejects raw-HTML, external-resource, event-handler, and prototype-pollution keys at build time. */
function assertSafeChartOptions(options: Record<string, unknown>, location: string, prefix = ''): void {
  const formatPath = (key: string) => (prefix === '' ? key : `${prefix}.${key}`);

  if (Object.hasOwn(options, 'annotations')) {
    throw new Error(`${location}: a \`${CHART_LANGUAGE}\` block cannot set \`${formatPath('annotations')}\``);
  }
  if (isRecord(options.chart)) {
    for (const forbidden of ['toolbar', 'locales'] as const) {
      if (Object.hasOwn(options.chart, forbidden)) {
        throw new Error(
          `${location}: a \`${CHART_LANGUAGE}\` block cannot set \`${formatPath(`chart.${forbidden}`)}\``,
        );
      }
    }
  }
  if (isRecord(options.fill) && Object.hasOwn(options.fill, 'image')) {
    throw new Error(`${location}: a \`${CHART_LANGUAGE}\` block cannot set \`${formatPath('fill.image')}\``);
  }

  const walk = (value: unknown, currentPath: string): void => {
    if (Array.isArray(value)) {
      value.forEach((item, index) => walk(item, `${currentPath}[${index}]`));
      return;
    }
    if (!isRecord(value)) return;
    for (const key of Object.keys(value)) {
      const nextPath = currentPath === '' ? key : `${currentPath}.${key}`;
      if (FORBIDDEN_KEYS.has(key)) {
        throw new Error(`${location}: a \`${CHART_LANGUAGE}\` block cannot set \`${nextPath}\``);
      }
      walk(value[key], nextPath);
    }
  };
  walk(options, prefix);

  if (Array.isArray(options.responsive)) {
    options.responsive.forEach((entry, index) => {
      if (isRecord(entry) && isRecord(entry.options)) {
        assertSafeChartOptions(entry.options, location, formatPath(`responsive[${index}].options`));
      }
    });
  }
}

/** Reports whether rendered page HTML contains at least one chart container. */
export function hasChartContainers(html: string): boolean {
  return html.includes(`class="${CHART_CONTAINER_CLASS}"`);
}

/**
 * Turns a ```chart block into `<div class="chart-container" data-chart="…">` for the client script in
 * `src/components/markdown-charts.astro`. The block's optional top-level `description` is not an
 * ApexCharts option: it becomes the container's `aria-label`, which otherwise is the required `title.text`.
 * The chart id is a hash of the options, so builds are reproducible. Invalid JSON, unsafe options, or a
 * missing title fails the build.
 */
export const chartBlocksPlugin = {
  name: 'chart-blocks',
  element: {
    filter: ['pre'],
    visit(node: HastElement, ctx: ChartVisitorContext): HastElement | undefined {
      const code = node.children?.find((child) => isElement(child, 'code'));
      if (code === undefined || codeLanguage(code) !== CHART_LANGUAGE) return undefined;
      const location = ctx.fileURL?.pathname ?? 'a Markdown file';
      let parsed: unknown;
      try {
        parsed = JSON.parse(ctx.textContent(code));
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        throw new Error(`${location}: a \`${CHART_LANGUAGE}\` block is not valid JSON: ${message}`, { cause: error });
      }
      if (!isRecord(parsed)) throw new Error(`${location}: a \`${CHART_LANGUAGE}\` block must hold a JSON object`);
      assertSafeChartOptions(parsed, location);
      const { description: _description, ...options } = parsed;
      const title = chartTitle(options);
      if (title === undefined) {
        throw new Error(`${location}: a \`${CHART_LANGUAGE}\` block needs a non-empty title.text`);
      }
      const id = `chart-${createHash('sha256').update(JSON.stringify(options)).digest('hex').slice(0, 12)}`;
      const chart = isRecord(options.chart) ? options.chart : {};
      const label = chartLabel(parsed) ?? title;
      const height =
        typeof chart.height === 'number' && Number.isFinite(chart.height) && chart.height > 0
          ? chart.height
          : undefined;
      // `role="figure"` gives the chart an accessible name while allowing ApexCharts' focusable
      // legend toggle buttons inside the container (which `role="img"` forbids under WCAG 4.1.2).
      return {
        type: 'element',
        tagName: 'div',
        properties: {
          className: [CHART_CONTAINER_CLASS],
          id,
          role: 'figure',
          ariaLabel: label,
          dataRequiresJs: '',
          dataChart: JSON.stringify({ ...options, chart: { ...chart, id } }),
          ...(height === undefined ? {} : { style: `min-height: ${height}px` }),
        },
        children: [],
      };
    },
  },
};

/**
 * Replaces each ```chart block with one line, so Markdown exports and the search index stay readable
 * instead of dumping raw ApexCharts JSON; pages keep the full numbers in a table after each chart.
 */
export function summarizeChartBlocks(body: string): string {
  const lines = body.split('\n');
  const output: string[] = [];
  let chartLines: string[] | null = null;
  let openingLine = '';

  for (const line of lines) {
    const trimmed = line.replace(/\r$/, '').trimEnd();
    if (chartLines === null) {
      if (trimmed === `\`\`\`${CHART_LANGUAGE}`) {
        openingLine = line;
        chartLines = [];
      } else {
        output.push(line);
      }
      continue;
    }
    if (trimmed === '```') {
      let summary = 'chart';
      try {
        const parsed: unknown = JSON.parse(chartLines.join('\n'));
        if (isRecord(parsed)) summary = chartLabel(parsed) ?? 'chart';
      } catch {
        // The site build rejects invalid chart JSON; keep the generic line here.
      }
      const lineEnding = openingLine.endsWith('\r') ? '\r' : '';
      output.push(`[Chart: ${summary}]${lineEnding}`);
      chartLines = null;
    } else {
      chartLines.push(line);
    }
  }

  if (chartLines !== null) {
    output.push(openingLine, ...chartLines);
  }

  return output.join('\n');
}

/**
 * Registers {@link chartBlocksPlugin} with Astro's default Sätteri Markdown processor. Sätteri takes hast
 * plugins through `satteri({ hastPlugins })`; adding to the default processor's options from an
 * integration avoids a direct dependency on `@astrojs/markdown-satteri`. Remove this workaround once Astro
 * exposes a public API to register Sätteri HAST plugins without adding `@astrojs/markdown-satteri` directly.
 */
export function markdownCharts(): AstroIntegration {
  return {
    name: 'markdown-charts',
    hooks: {
      'astro:config:setup': ({ config }) => {
        const { processor } = config.markdown;
        const hastPlugins = (processor.options as { hastPlugins?: unknown } | undefined)?.hastPlugins;
        if (processor.name !== 'satteri' || !Array.isArray(hastPlugins)) {
          throw new Error(`markdown-charts supports the Sätteri Markdown processor, not "${processor.name}"`);
        }
        hastPlugins.push(chartBlocksPlugin);
      },
    },
  };
}
