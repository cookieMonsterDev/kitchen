import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { build as astroBuild } from 'astro';
import {
  CHART_LANGUAGE,
  chartBlocksPlugin,
  hasChartContainers,
  markdownCharts,
  summarizeChartBlocks,
  type ChartVisitorContext,
  type HastElement,
} from '../src/lib/rehype-chart.ts';

function codeBlock(language: string | undefined, content: string): { node: HastElement; ctx: ChartVisitorContext } {
  const code: HastElement = {
    type: 'element',
    tagName: 'code',
    properties: language === undefined ? {} : { className: [`language-${language}`] },
    children: [],
  };
  const node: HastElement = {
    type: 'element',
    tagName: 'pre',
    children: [code],
  };
  const ctx: ChartVisitorContext = {
    fileURL: new URL('file:///docs/performance.md'),
    textContent: (element) => (element === code ? content : ''),
  };
  return { node, ctx };
}

async function buildMarkdownFixture(markdown: string): Promise<string> {
  const tmpDir = mkdtempSync(path.join(os.tmpdir(), 'sous-docs-chart-'));
  try {
    const pagesDir = path.join(tmpDir, 'src', 'pages');
    mkdirSync(pagesDir, { recursive: true });
    writeFileSync(path.join(pagesDir, 'index.md'), markdown);
    await astroBuild({
      configFile: false,
      root: tmpDir,
      outDir: path.join(tmpDir, 'dist'),
      cacheDir: path.join(tmpDir, '.astro'),
      logLevel: 'silent',
      markdown: {
        syntaxHighlight: { type: 'shiki', excludeLangs: [CHART_LANGUAGE] },
      },
      integrations: [markdownCharts()],
    });
    return readFileSync(path.join(tmpDir, 'dist', 'index.html'), 'utf8');
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
}

describe('chartBlocksPlugin', () => {
  it('turns a valid chart block into a chart container with a deterministic id and aria-label from description', () => {
    const payload = {
      description: 'Bar chart of median latency in milliseconds.',
      chart: { type: 'bar', height: 320 },
      title: { text: 'Median latency (ms)' },
      series: [{ name: 'Read', data: [2.7, 1.6] }],
    };
    const { node: firstNode, ctx: firstCtx } = codeBlock(CHART_LANGUAGE, JSON.stringify(payload));
    const first = chartBlocksPlugin.element.visit(firstNode, firstCtx);

    assert.ok(first);
    assert.equal(first.tagName, 'div');
    assert.deepEqual(first.properties?.className, ['chart-container']);
    assert.equal(first.properties?.role, 'figure');
    assert.equal(first.properties?.ariaLabel, payload.description);
    assert.equal(first.properties?.dataRequiresJs, '');
    assert.equal(first.properties?.style, 'min-height: 320px');
    assert.match(String(first.properties?.id), /^chart-[0-9a-f]{12}$/);

    const encoded = JSON.parse(String(first.properties?.dataChart)) as Record<string, unknown>;
    assert.equal('description' in encoded, false);
    assert.equal((encoded.chart as Record<string, unknown>).id, first.properties?.id);

    // Same chart options with a different description keep the same deterministic id.
    const { node: secondNode, ctx: secondCtx } = codeBlock(
      CHART_LANGUAGE,
      JSON.stringify({ ...payload, description: 'Another accessible description.' }),
    );
    const second = chartBlocksPlugin.element.visit(secondNode, secondCtx);
    assert.equal(second?.properties?.id, first.properties?.id);

    // Different chart options produce a different id.
    const { node: thirdNode, ctx: thirdCtx } = codeBlock(
      CHART_LANGUAGE,
      JSON.stringify({ ...payload, series: [{ name: 'Read', data: [3.1, 1.6] }] }),
    );
    const third = chartBlocksPlugin.element.visit(thirdNode, thirdCtx);
    assert.notEqual(third?.properties?.id, first.properties?.id);
  });

  it('falls back to title.text for aria-label when description is omitted or blank', () => {
    const payload = {
      description: '   ',
      chart: { type: 'bar' },
      title: { text: 'CPU cores' },
      series: [{ name: 'CPU', data: [0.5, 1.1] }],
    };
    const { node, ctx } = codeBlock(CHART_LANGUAGE, JSON.stringify(payload));
    const result = chartBlocksPlugin.element.visit(node, ctx);
    assert.equal(result?.properties?.ariaLabel, 'CPU cores');
    assert.equal('style' in (result?.properties ?? {}), false);
  });

  it('throws on invalid JSON and preserves the parse error as cause', () => {
    const { node, ctx } = codeBlock(CHART_LANGUAGE, '{ invalid json');
    assert.throws(
      () => chartBlocksPlugin.element.visit(node, ctx),
      (error: unknown) => {
        assert.ok(error instanceof Error);
        assert.match(error.message, /\/docs\/performance\.md: a `chart` block is not valid JSON/);
        assert.ok(error.cause instanceof SyntaxError);
        return true;
      },
    );
  });

  it('throws on non-object JSON', () => {
    for (const raw of ['[1, 2, 3]', '"text"', '42', 'null']) {
      const { node, ctx } = codeBlock(CHART_LANGUAGE, raw);
      assert.throws(
        () => chartBlocksPlugin.element.visit(node, ctx),
        /\/docs\/performance\.md: a `chart` block must hold a JSON object/,
      );
    }
  });

  it('throws when title.text is missing or empty', () => {
    for (const payload of [{}, { title: {} }, { title: { text: '' } }, { title: { text: '   ' } }]) {
      const { node, ctx } = codeBlock(CHART_LANGUAGE, JSON.stringify(payload));
      assert.throws(
        () => chartBlocksPlugin.element.visit(node, ctx),
        /\/docs\/performance\.md: a `chart` block needs a non-empty title\.text/,
      );
    }
  });

  it('rejects unsafe raw-HTML, external-resource, event, and prototype keys', () => {
    const base = { title: { text: 'Latency' }, series: [{ name: 'Read', data: [1] }] };
    const cases: Array<[string, RegExp]> = [
      [JSON.stringify({ ...base, annotations: { xaxis: [] } }), /cannot set `annotations`/],
      [JSON.stringify({ ...base, chart: { type: 'bar', toolbar: { show: true } } }), /cannot set `chart\.toolbar`/],
      [JSON.stringify({ ...base, chart: { type: 'bar', locales: [] } }), /cannot set `chart\.locales`/],
      [
        JSON.stringify({ ...base, fill: { image: { src: ['https://example.com/a.png'] } } }),
        /cannot set `fill\.image`/,
      ],
      [JSON.stringify({ ...base, chart: { type: 'bar', events: {} } }), /cannot set `chart\.events`/],
      [
        JSON.stringify({ ...base, responsive: [{ breakpoint: 480, options: { annotations: {} } }] }),
        /cannot set `responsive\[0\]\.options\.annotations`/,
      ],
      ['{"title":{"text":"Latency"},"__proto__":{"polluted":true}}', /cannot set `__proto__`/],
      [JSON.stringify({ ...base, constructor: {} }), /cannot set `constructor`/],
    ];
    for (const [raw, pattern] of cases) {
      const { node, ctx } = codeBlock(CHART_LANGUAGE, raw);
      assert.throws(() => chartBlocksPlugin.element.visit(node, ctx), pattern);
    }
  });

  it('leaves non-chart code blocks untouched', () => {
    for (const language of ['json', 'sh', undefined]) {
      const { node, ctx } = codeBlock(language, '{ not json }');
      assert.equal(chartBlocksPlugin.element.visit(node, ctx), undefined);
    }
  });
});

describe('markdownCharts', () => {
  it('registers chartBlocksPlugin on the Sätteri processor and rejects others', () => {
    const integration = markdownCharts();
    const setup = integration.hooks['astro:config:setup'];
    assert.ok(setup);

    const hastPlugins: unknown[] = [];
    setup({ config: { markdown: { processor: { name: 'satteri', options: { hastPlugins } } } } } as never);
    assert.deepEqual(hastPlugins, [chartBlocksPlugin]);

    assert.throws(
      () => setup({ config: { markdown: { processor: { name: 'remark', options: {} } } } } as never),
      /supports the Sätteri Markdown processor, not "remark"/,
    );
    assert.throws(
      () => setup({ config: { markdown: { processor: { name: 'satteri', options: undefined } } } } as never),
      /supports the Sätteri Markdown processor/,
    );
  });

  it('builds valid chart blocks and fails the Astro build on invalid chart blocks', async () => {
    const validMarkdown = [
      '---',
      'title: Valid',
      '---',
      '',
      '```chart',
      JSON.stringify({
        description: 'Latency summary',
        chart: { type: 'bar', height: 260 },
        title: { text: 'Median latency (ms)' },
        series: [{ name: 'Read', data: [1.6] }],
      }),
      '```',
    ].join('\n');
    const html = await buildMarkdownFixture(validMarkdown);
    assert.equal(hasChartContainers(html), true);
    assert.match(html, /role="figure"/);
    assert.match(html, /aria-label="Latency summary"/);
    assert.match(html, /data-requires-js/);

    const invalidJsonMarkdown = ['---', 'title: Bad JSON', '---', '', '```chart', '{ broken', '```'].join('\n');
    await assert.rejects(() => buildMarkdownFixture(invalidJsonMarkdown), /is not valid JSON/);

    const missingTitleMarkdown = [
      '---',
      'title: Missing title',
      '---',
      '',
      '```chart',
      JSON.stringify({ chart: { type: 'bar' }, series: [{ name: 'Read', data: [1] }] }),
      '```',
    ].join('\n');
    await assert.rejects(() => buildMarkdownFixture(missingTitleMarkdown), /needs a non-empty title\.text/);

    const unsafeOptionMarkdown = [
      '---',
      'title: Unsafe',
      '---',
      '',
      '```chart',
      JSON.stringify({ title: { text: 'Unsafe' }, annotations: { xaxis: [] } }),
      '```',
    ].join('\n');
    await assert.rejects(() => buildMarkdownFixture(unsafeOptionMarkdown), /cannot set `annotations`/);
  });
});

describe('hasChartContainers', () => {
  it('detects chart containers in rendered HTML', () => {
    assert.equal(hasChartContainers('<div class="chart-container" id="chart-1234567890ab"></div>'), true);
    assert.equal(hasChartContainers('<div class="prose"><p>No charts here</p></div>'), false);
  });
});

describe('summarizeChartBlocks', () => {
  it('replaces chart blocks with a readable summary line and preserves other code fences and unclosed fences', () => {
    const markdown = [
      'Before',
      '',
      '```chart',
      JSON.stringify({ description: 'Median latency chart.', title: { text: 'Median latency' } }),
      '```',
      '',
      '```chart',
      JSON.stringify({ title: { text: 'CPU cores' } }),
      '```',
      '',
      '```sh',
      'cargo bench',
      '```',
      '',
      '```chart',
      '{"title": {"text": "Unclosed"}}',
    ].join('\n');

    const summarized = summarizeChartBlocks(markdown);
    assert.equal(
      summarized,
      [
        'Before',
        '',
        '[Chart: Median latency chart.]',
        '',
        '[Chart: CPU cores]',
        '',
        '```sh',
        'cargo bench',
        '```',
        '',
        '```chart',
        '{"title": {"text": "Unclosed"}}',
      ].join('\n'),
    );
  });
});
