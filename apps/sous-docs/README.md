<p align="center">
  <img src="public/logos/sous-docs.svg" alt="" width="96" height="96">
</p>

<h1 align="center">sous-docs</h1>

The [documentation site](https://cookiemonsterdev.github.io/kitchen/) of the apps in this repository, built with [Astro](https://astro.build) and published to GitHub Pages.

## Local development

From this folder:

```sh
pnpm install
pnpm dev          # http://localhost:4321/kitchen/
pnpm format       # format
pnpm format:check # format check
pnpm typecheck    # types, and the frontmatter of the pages
pnpm test         # unit tests
pnpm build        # the site, in dist/
```

These need the built site:

```sh
pnpm preview      # serve it
pnpm check:links  # links and anchors, also those in the other Markdown files of the repository
pnpm test:browser # unit and Playwright browser tests; needs `pnpm exec playwright install chromium` once
```

## Adding a page

Add a Markdown file to `src/content/docs/<app>/<section>/`. The sections are in [`src/lib/docs.ts`](src/lib/docs.ts), such as `start` and `guides`. The page appears at `/docs/<app>/<section>/<file>/`, in the sidebar, in the search and in [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt).

```md
---
title: Webhooks
description: One sentence for the search and for previews of links.
order: 2
---
```

`order` sorts the pages of a section. The title is the heading of the page, so start the content without one.

Link to another page relative to the address of the page, such as `../storage/#providers` or `../../reference/api/`. Link to a file outside of the site with its address on GitHub.

## Charts

Fenced `chart` blocks hold an ApexCharts options object as strict JSON and render with [ApexCharts](https://apexcharts.com/) only on pages that include one:

- `title.text` is required and must be non-empty; invalid JSON, missing titles, or unsafe options fail the build.
- An optional top-level `description` sets the container's `aria-label` (falling back to `title.text`) and is used in Markdown exports and the search index.
- Keep a data table directly under each chart so every value remains readable without JavaScript and for screen readers.

## Adding an app

1. Write at least `src/content/docs/<app>/start/introduction.md`, to which the home page and the app switcher link.
2. Add the logo `public/logos/<app>.svg`, with the square and the colors of the others.
3. Add the app to the list in [`src/lib/apps.ts`](src/lib/apps.ts).

The app then appears in the app switcher, on the home page, in the search and in `llms.txt`, with the version from its `Cargo.toml`.

## Images

`public/og-image.png` is a screenshot of the top of the home page, 1200 by 630 pixels, and `public/apple-touch-icon.png` is the logo with 180 by 180. Replace them when the logo or that text changes.
