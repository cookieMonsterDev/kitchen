import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';

const DESKTOP = { width: 1440, height: 900 };
const MOBILE = { width: 390, height: 844 };
const PAGE = 'docs/sous-files/guides/processing/';
const PERFORMANCE_PAGE = 'docs/sous-files/reference/performance/';

async function expectAccessible(page: Page) {
  const { violations } = await new AxeBuilder({ page }).analyze();
  expect(violations).toEqual([]);
}

for (const [device, viewport] of Object.entries({ desktop: DESKTOP, mobile: MOBILE })) {
  for (const path of [
    '',
    PAGE,
    'docs/sous-files/providers/amazon-s3/',
    'docs/sous-realtime/guides/hosting/',
    'docs/sous-push/guides/stories-and-preview/',
    'missing/',
  ]) {
    test(`/${path} is accessible on ${device}`, async ({ page }) => {
      await page.setViewportSize(viewport);
      await page.goto(path);
      await expectAccessible(page);
    });
  }
}

test('the home page lists each app by display name without default-app hero buttons', async ({ page }) => {
  await page.setViewportSize(DESKTOP);
  await page.goto('');
  await expect(page.getByRole('link', { name: 'Get started', exact: true })).toHaveCount(0);
  await expect(page.getByRole('link', { name: 'Introduction', exact: true })).toHaveCount(0);
  await expect(page.getByRole('link', { name: 'Sous Files', exact: true })).toHaveAttribute(
    'href',
    /\/docs\/sous-files\/start\/introduction\/$/,
  );
  await expect(page.getByRole('link', { name: 'Sous Realtime', exact: true })).toHaveAttribute(
    'href',
    /\/docs\/sous-realtime\/start\/introduction\/$/,
  );
  await expect(page.getByRole('link', { name: 'Sous Push', exact: true })).toHaveAttribute(
    'href',
    /\/docs\/sous-push\/start\/introduction\/$/,
  );

  for (const viewport of [DESKTOP, MOBILE, { width: 320, height: 800 }]) {
    await page.setViewportSize(viewport);
    const stage = await page.locator('.hero-stage').boundingBox();
    const canvas = await page.locator('.hero-canvas').boundingBox();
    expect(stage).not.toBeNull();
    expect(canvas).not.toBeNull();
    const stageCenter = stage!.x + stage!.width / 2;
    const canvasCenter = canvas!.x + canvas!.width / 2;
    expect(Math.abs(canvasCenter - stageCenter)).toBeLessThanOrEqual(1);

    const cardHeights = await page
      .locator('section[aria-labelledby="choose-app"] li')
      .evaluateAll((cards) => cards.map((card) => Math.round(card.getBoundingClientRect().height)));
    expect(new Set(cardHeights).size).toBe(1);
  }
});

test('search opens with the keyboard, finds a page of an app, and goes there', async ({ page }) => {
  await page.goto('');
  const button = page.getByRole('button', { name: 'Search documentation' });
  await button.click();
  await page.getByRole('combobox', { name: 'Search terms' }).fill('SOUS_FILES_LEASE_SECONDS');
  const results = page.getByRole('listbox', { name: 'Search results' }).getByRole('option');
  await expect(results.first()).toContainText('Sous Files · Reference');
  await expectAccessible(page);

  await page.keyboard.press('Control+k');
  await expect(button).toBeFocused();
  await page.keyboard.press('Control+k');
  await expect(page.getByRole('combobox', { name: 'Search terms' })).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL(/\/docs\/sous-files\/reference\/configuration\//);
});

test('search ranks titles before headings, and opens the heading that matches', async ({ page }) => {
  await page.goto('');
  await page.getByRole('button', { name: 'Search documentation' }).click();
  const terms = page.getByRole('combobox', { name: 'Search terms' });
  const first = page.getByRole('listbox', { name: 'Search results' }).getByRole('option').first();
  await terms.fill('webhooks');
  await expect(first).toHaveAttribute('href', /\/guides\/webhooks\//);
  await terms.fill('rotate the secret');
  await expect(first).toHaveAttribute('href', /\/guides\/webhooks\/#rotate-the-secret$/);
});

test('the arrow keys choose a search result', async ({ page }) => {
  await page.goto('');
  await page.getByRole('button', { name: 'Search documentation' }).click();
  await page.getByRole('combobox', { name: 'Search terms' }).fill('bucket');
  const results = page.getByRole('listbox', { name: 'Search results' }).getByRole('option');
  await expect(results.first()).toHaveAttribute('aria-selected', 'true');
  await page.keyboard.press('ArrowDown');
  await expect(results.nth(1)).toHaveAttribute('aria-selected', 'true');
  await page.keyboard.press('ArrowUp');
  await page.keyboard.press('ArrowUp');
  await expect(results.last()).toHaveAttribute('aria-selected', 'true');
});

test('search can be retried after its index did not load', async ({ page }) => {
  await page.route('**/search-index.json', (route) => route.fulfill({ status: 503 }));
  await page.goto('');
  await page.getByRole('button', { name: 'Search documentation' }).click();
  const retry = page.getByRole('button', { name: 'Retry search' });
  await expect(retry).toBeVisible();
  await page.unroute('**/search-index.json');
  await retry.click();
  await page.getByRole('combobox', { name: 'Search terms' }).fill('webhook');
  await expect(page.getByRole('listbox', { name: 'Search results' }).getByRole('option').first()).toBeVisible();
});

test('the app switcher leads to the introduction of an app', async ({ page }) => {
  await page.setViewportSize(DESKTOP);
  await page.goto(PAGE);
  const switcher = page.locator('.docs-column .app-switcher');
  const app = switcher.getByRole('navigation', { name: 'Apps' }).getByRole('link', { name: /^Sous Files/ });

  await switcher.locator('summary').click();
  await expect(switcher.locator('summary svg.logo-sous-files')).toBeVisible();
  await expect(app.locator('svg.logo-sous-files')).toBeVisible();
  await expect(app).toHaveAttribute('aria-current', 'true');
  await expectAccessible(page);
  await page.keyboard.press('Escape');
  await expect(app).toBeHidden();
  await expect(switcher.locator('summary')).toBeFocused();

  await switcher.locator('summary').click();
  await page.getByRole('heading', { level: 1 }).click();
  await expect(app).toBeHidden();

  await switcher.locator('summary').click();
  await switcher.getByRole('link', { name: /^Sous Realtime/ }).click();
  await expect(page).toHaveURL(/\/docs\/sous-realtime\/start\/introduction\/$/);
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Introduction');
  await expect(switcher.locator('summary')).toContainText('Sous Realtime');
});

test('the mobile menu keeps the focus, and Escape closes the switcher before the menu', async ({ page }) => {
  await page.setViewportSize(MOBILE);
  await page.goto(PAGE);
  const opener = page.getByRole('button', { name: 'Open documentation menu' });
  await opener.click();
  const menu = page.getByRole('dialog', { name: 'Documentation menu' });
  await expect(menu.getByRole('link', { name: 'Processing' })).toHaveAttribute('aria-current', 'page');
  await expectAccessible(page);

  await menu.locator('.app-switcher summary').click();
  await page.keyboard.press('Escape');
  await expect(menu.getByRole('navigation', { name: 'Apps' })).toBeHidden();
  await expect(menu).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(menu).toBeHidden();
  await expect(opener).toBeFocused();
});

test('the open mobile menu has the search and the link of the header at the same places', async ({ page }) => {
  await page.setViewportSize(MOBILE);
  await page.goto(PAGE);
  const banner = page.getByRole('banner');
  await expect(banner.getByRole('link', { name: 'Kitchen' })).toBeHidden();
  const search = await banner.getByRole('button', { name: 'Search documentation' }).boundingBox();
  const link = await banner.getByRole('link', { name: 'GitHub repository' }).boundingBox();

  await page.getByRole('button', { name: 'Open documentation menu' }).click();
  const menu = page.getByRole('dialog', { name: 'Documentation menu' });
  const menuSearch = menu.getByRole('button', { name: 'Search documentation' });
  expect(await menuSearch.boundingBox()).toEqual(search);
  expect(await menu.getByRole('link', { name: 'GitHub repository' }).boundingBox()).toEqual(link);

  await menuSearch.click();
  await page.getByRole('combobox', { name: 'Search terms' }).fill('hosting');
  await expect(page.getByRole('option').first()).toContainText('Hosting');
  await page.keyboard.press('Enter');
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Hosting');
});

test('the sidebar shows the current page, and stays where it was on the page before', async ({ page }) => {
  await page.setViewportSize(DESKTOP);
  await page.goto('docs/sous-files/internals/design-decisions/');
  const sidebar = page.locator('#sidebar');
  await expect(sidebar.getByRole('link', { name: 'Design decisions' })).toBeInViewport({ ratio: 1 });
  await expect(sidebar.locator('.app-switcher')).toBeInViewport({ ratio: 1 });

  const link = sidebar.getByRole('link', { name: 'Configuration' });
  const before = await link.boundingBox();
  await link.click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Configuration');
  expect(await link.boundingBox()).toEqual(before);
});

test('the contents of a page close after a choice on mobile', async ({ page }) => {
  await page.setViewportSize(MOBILE);
  await page.goto(PAGE);
  await page.getByText('On this page').filter({ visible: true }).click();
  const heading = page.getByRole('navigation', { name: 'On this page' }).getByRole('link', { name: 'Recipes' });
  await heading.click();
  await expect(heading).toBeHidden();
  await expect(page.getByRole('heading', { name: 'Recipes' })).toBeInViewport();
});

test('code can be copied', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  await page.goto('docs/sous-files/guides/hosting/');
  await page.getByRole('button', { name: 'Copy code' }).first().click();
  await expect(page.getByRole('status').filter({ hasText: 'Copied' })).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toMatch(
    /^docker pull ghcr\.io\/cookiemonsterdev\/sous-files:\S+$/,
  );

  await page.getByRole('button', { name: 'Copy page' }).click();
  await expect(page.getByRole('status').filter({ hasText: 'Page copied' })).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toContain('# Hosting');
});

test('pages fit a width of 320 pixels, and what overflows scrolls with the keyboard', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 800 });
  const references = ['sous-realtime', 'sous-files', 'sous-push'].map((app) => `docs/${app}/reference/configuration/`);
  for (const path of ['', 'missing/', PAGE, 'docs/sous-push/guides/stories-and-preview/', ...references]) {
    await page.goto(path);
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);
  }
  const table = page.locator('.prose table').first();
  await expect(table).toHaveAttribute('tabindex', '0');
});

test('benchmark charts render SVG, stay accessible, and do not overflow at 320 pixels', async ({ page }) => {
  await page.setViewportSize(DESKTOP);
  await page.goto(PERFORMANCE_PAGE);

  const containers = page.locator('.chart-container[data-chart]');
  await expect(containers).toHaveCount(6);

  const count = await containers.count();
  for (let index = 0; index < count; index++) {
    const container = containers.nth(index);
    await container.scrollIntoViewIfNeeded();
    await expect(container).toHaveAttribute('id', /^chart-[0-9a-f]{12}$/);
    await expect(container).toHaveAttribute('role', 'figure');
    const label = await container.getAttribute('aria-label');
    expect(label?.trim().length ?? 0).toBeGreaterThan(0);
    await expect(container.locator('svg.apexcharts-svg')).toBeVisible();
  }
  await expectAccessible(page);

  // Legend series can be toggled with the keyboard.
  const firstLegendButton = containers.first().locator('.apexcharts-legend-series[role="button"]').first();
  await firstLegendButton.focus();
  await expect(firstLegendButton).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(firstLegendButton).toHaveAttribute('aria-pressed', 'true');
  await page.keyboard.press('Enter');
  await expect(firstLegendButton).toHaveAttribute('aria-pressed', 'false');

  // Keyboard navigation and narrow viewport layout with rendered charts.
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto(PERFORMANCE_PAGE);
  for (let index = 0; index < count; index++) {
    const container = containers.nth(index);
    await container.scrollIntoViewIfNeeded();
    await expect(container.locator('svg.apexcharts-svg')).toBeVisible();
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);
  await expect(page.locator('.prose table').first()).toHaveAttribute('tabindex', '0');
  await expectAccessible(page);

  // Pages without charts do not include chart containers or request chart/ApexCharts scripts.
  let hasLoadedChartScript = false;
  page.on('request', (request) => {
    const url = request.url();
    if (url.includes('apexcharts') || url.includes('markdown-charts')) hasLoadedChartScript = true;
  });
  for (const path of [PAGE, 'docs/sous-realtime/reference/configuration/']) {
    await page.goto(path);
    await page.waitForLoadState('networkidle');
    await expect(page.locator('.chart-container')).toHaveCount(0);
    const hasScriptTag = await page.evaluate(() =>
      [...document.querySelectorAll('script[src]')].some((script) =>
        (script.getAttribute('src') ?? '').includes('markdown-charts'),
      ),
    );
    expect(hasScriptTag).toBe(false);
  }
  expect(hasLoadedChartScript).toBe(false);
});

test('sous-realtime benchmark charts render with min-max tooltips, stay accessible, and fit 320 pixels', async ({
  page,
}) => {
  const realtimePerf = 'docs/sous-realtime/reference/performance/';
  await page.setViewportSize(DESKTOP);
  await page.goto(realtimePerf);

  const containers = page.locator('.chart-container[data-chart]');
  const count = await containers.count();
  expect(count).toBeGreaterThanOrEqual(20);

  const first = containers.first();
  await first.scrollIntoViewIfNeeded();
  await expect(first.locator('svg.apexcharts-svg')).toBeVisible();
  await expect(first).toHaveAttribute('aria-label', /messages per second/i);
  await expect(first).toContainText('One channel (1k subs) *');

  // Hovering a bar displays the median and min–max range in the tooltip.
  const firstBar = first.locator('.apexcharts-bar-area').first();
  await firstBar.hover();
  await expect(first.locator('.apexcharts-tooltip')).toContainText('57.3k (54.7k–57.3k)');

  await expectAccessible(page);

  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto(realtimePerf);
  await containers.first().scrollIntoViewIfNeeded();
  await expect(containers.first().locator('svg.apexcharts-svg')).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);

  const href = await page.getByRole('link', { name: 'View Markdown' }).getAttribute('href');
  const markdown = await (await page.request.get(href ?? '')).text();
  expect(markdown).toContain('[Chart: Grouped bar chart of messages per second');
  expect(markdown).not.toContain('```chart');
});

test('the 404 page keeps the sidebar on desktop and goes back to the previous page', async ({ page }) => {
  await page.setViewportSize(DESKTOP);
  await page.goto(PAGE);
  await page.goto('missing/');
  await expect(page.locator('#sidebar').getByRole('link', { name: 'Getting started' })).toBeVisible();
  await expect(page.locator('#missing-path')).toContainText('/missing/');
  await page.getByRole('button', { name: 'Go back' }).click();
  await expect(page).toHaveURL(new RegExp(`${PAGE}$`));
});

test('header controls share standardized heights on desktop and touch-sized heights on mobile', async ({ page }) => {
  await page.setViewportSize(DESKTOP);
  await page.goto(PAGE);
  const banner = page.getByRole('banner');
  const searchDesktop = await banner.getByRole('button', { name: 'Search documentation' }).boundingBox();
  const githubDesktop = await banner.getByRole('link', { name: 'GitHub repository' }).boundingBox();
  expect(searchDesktop?.height).toBe(36);
  expect(githubDesktop?.height).toBe(36);

  await page.setViewportSize(MOBILE);
  const menuMobile = await banner.getByRole('button', { name: 'Open documentation menu' }).boundingBox();
  const searchMobile = await banner.getByRole('button', { name: 'Search documentation' }).boundingBox();
  const githubMobile = await banner.getByRole('link', { name: 'GitHub repository' }).boundingBox();
  expect(menuMobile?.height).toBe(44);
  expect(searchMobile?.height).toBe(44);
  expect(githubMobile?.height).toBe(44);
});

test('search input prevents mobile auto-zoom, disables spellcheck, and closes via icon button', async ({ page }) => {
  await page.setViewportSize(MOBILE);
  await page.goto(PAGE);
  const trigger = page.getByRole('button', { name: 'Search documentation' });
  await trigger.click();

  const input = page.getByRole('combobox', { name: 'Search terms' });
  await expect(input).toHaveAttribute('spellcheck', 'false');
  await expect(input).toHaveAttribute('autocomplete', 'off');
  const fontSize = await input.evaluate((el) => Number.parseFloat(getComputedStyle(el).fontSize));
  expect(fontSize).toBeGreaterThanOrEqual(16);

  await page.getByRole('button', { name: 'Close search' }).click();
  await expect(input).toBeHidden();
  await expect(trigger).toBeFocused();
});

test('overflowing tables show horizontal scroll fade cues and code blocks use Geist Mono', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto('docs/sous-files/reference/configuration/');

  const wrap = page.locator('.prose .table-scroll-wrap').first();
  const table = wrap.locator('table');
  await expect(table).toHaveAttribute('tabindex', '0');
  await expect(wrap).toHaveAttribute('data-scroll-fade-left', 'false');
  await expect(wrap).toHaveAttribute('data-scroll-fade-right', 'true');

  await table.evaluate((el) => {
    el.scrollLeft = 80;
    el.dispatchEvent(new Event('scroll'));
  });
  await expect(wrap).toHaveAttribute('data-scroll-fade-left', 'true');

  const codeBlock = page.locator('pre.astro-code').first();
  await expect(codeBlock).toHaveAttribute('translate', 'no');
  const fontFamily = await codeBlock.evaluate((el) => getComputedStyle(el).fontFamily);
  expect(fontFamily).toContain('Geist Mono Variable');
});

test('introduction pages show accessible SVG data-flow diagrams that fit 320 pixels', async ({ page }) => {
  for (const [appId, title] of [
    ['sous-files', /sous-files upload and processing flow/i],
    ['sous-realtime', /sous-realtime data flow/i],
    ['sous-push', /sous-push message flow/i],
  ] as const) {
    const path = `docs/${appId}/start/introduction/`;
    await page.setViewportSize(DESKTOP);
    await page.goto(path);
    const diagram = page.locator('figure.intro-diagram svg[role="img"]');
    await expect(diagram).toBeVisible();
    await expect(diagram).toHaveAccessibleName(title);
    await expectAccessible(page);

    await page.setViewportSize({ width: 320, height: 800 });
    await expect(diagram).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);
  }
});

test('reduced motion collapses transitions and keeps the mobile menu usable', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.setViewportSize(MOBILE);
  await page.goto(PAGE);

  const opener = page.getByRole('button', { name: 'Open documentation menu' });
  await opener.click();
  const menu = page.getByRole('dialog', { name: 'Documentation menu' });
  await expect(menu).toBeVisible();
  const duration = await menu
    .locator('.docs-menu-panel')
    .evaluate((el) => Number.parseFloat(getComputedStyle(el).transitionDuration));
  expect(duration).toBeLessThanOrEqual(0.001);

  await page.getByRole('button', { name: 'Close documentation menu' }).click();
  await expect(menu).toBeHidden();
});

test('controls that need JavaScript do not move the page while it loads', async ({ page }) => {
  await page.addInitScript(() => {
    const shifts: number[] = [];
    Object.assign(window, { shifts });
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) shifts.push((entry as PerformanceEntry & { value: number }).value);
    }).observe({ type: 'layout-shift', buffered: true });
  });
  for (const viewport of [DESKTOP, MOBILE]) {
    await page.setViewportSize(viewport);
    await page.goto(PAGE);
    await expect(page.getByRole('button', { name: 'Copy code' }).first()).toBeVisible();
    await page.waitForLoadState('networkidle');
    const shifts = await page.evaluate(() => (window as unknown as { shifts: number[] }).shifts);
    expect(shifts.reduce((sum, value) => sum + value, 0)).toBeLessThan(0.01);
  }
});

test.describe('without JavaScript', () => {
  test.use({ javaScriptEnabled: false });

  for (const [device, viewport] of Object.entries({ desktop: DESKTOP, mobile: MOBILE })) {
    test(`the pages and apps are linked on ${device}`, async ({ page }) => {
      await page.setViewportSize(viewport);
      await page.goto(PAGE);
      await expect(page.getByRole('button', { name: 'Search documentation' })).toBeHidden();
      await page.locator('.app-switcher summary').filter({ visible: true }).click();
      await expect(page.getByRole('navigation', { name: 'Apps' }).getByRole('link').first()).toBeVisible();
      await page.locator('.app-switcher summary').filter({ visible: true }).click();
      await page.getByRole('link', { name: 'Storage', exact: true }).filter({ visible: true }).first().click();
      await expect(page.getByRole('heading', { level: 1 })).toHaveText('Storage');
    });
  }

  test('a page has a Markdown version', async ({ page }) => {
    await page.goto(PAGE);
    const href = await page.getByRole('link', { name: 'View Markdown' }).getAttribute('href');
    const markdown = await (await page.request.get(href ?? '')).text();
    expect(markdown).toContain('# Processing');
    expect(markdown).toContain('https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/processing/');
  });

  test('the 404 page keeps navigation links and hides the back button', async ({ page }) => {
    await page.setViewportSize(DESKTOP);
    await page.goto('missing/');
    await expect(page.getByRole('button', { name: 'Go back' })).toBeHidden();
    await expect(page.getByRole('link', { name: 'Back to home' })).toBeVisible();
    await expect(page.locator('#sidebar').getByRole('link', { name: 'Introduction' })).toBeVisible();
  });

  test('introduction data-flow diagrams render without JavaScript', async ({ page }) => {
    for (const appId of ['sous-files', 'sous-realtime', 'sous-push']) {
      await page.setViewportSize(DESKTOP);
      await page.goto(`docs/${appId}/start/introduction/`);
      await expect(page.locator('figure.intro-diagram svg[role="img"]')).toBeVisible();
    }
  });

  test('the benchmark page hides chart placeholders and keeps every table readable', async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 800 });
    await page.goto(PERFORMANCE_PAGE);
    const containers = page.locator('.chart-container');
    await expect(containers).toHaveCount(6);
    for (let index = 0; index < 6; index++) {
      await expect(containers.nth(index)).toBeHidden();
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);
    await expect(page.locator('.prose table').first()).toContainText('15,000');
    await expect(page.locator('.prose table').nth(1)).toContainText('270 / 383');

    const href = await page.getByRole('link', { name: 'View Markdown' }).getAttribute('href');
    const markdown = await (await page.request.get(href ?? '')).text();
    expect(markdown).toContain('[Chart: Grouped bar chart of SQLite median latency');
    expect(markdown).not.toContain('```chart');
  });
});
