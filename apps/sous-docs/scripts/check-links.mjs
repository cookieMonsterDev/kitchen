// Checks the links and anchors between the built site and the Markdown files of the repository.
// Links to other sites are not checked.
import { execFileSync } from 'node:child_process';
import { existsSync, globSync, readFileSync } from 'node:fs';
import path from 'node:path';

const SITE = 'https://cookiemonsterdev.github.io/kitchen/';
const REPOSITORY = 'https://github.com/cookieMonsterDev/kitchen/';
const FILE_ON_GITHUB = new RegExp(`^${REPOSITORY}(?:blob|tree|edit)/master/`);

const app = path.resolve(import.meta.dirname, '..');
const root = path.resolve(app, '../..');
const output = path.join(app, 'dist');
const problems = [];

if (!existsSync(output)) {
  console.error('Build the site first: pnpm build');
  process.exit(1);
}

const pages = globSync('**/*.html', { cwd: output });
for (const page of pages) {
  const url = new URL(page.replace(/index\.html$/, ''), SITE);
  for (const link of attributeLinks(read(path.join(output, page)))) check(link, url, `dist/${page}`);
}

// The pages of the site are Markdown too, but were just checked as HTML.
const documents = execFileSync('git', ['ls-files', '-co', '--exclude-standard', '*.md'], {
  cwd: root,
  encoding: 'utf8',
})
  .split('\n')
  .filter(
    (file) => file !== '' && !file.startsWith('apps/sous-docs/src/content/') && existsSync(path.join(root, file)),
  );
for (const file of documents) {
  const text = read(path.join(root, file));
  const url = new URL(`blob/master/${file}`, REPOSITORY);
  for (const link of markdownLinks(text)) check(link, url, file);
  // The files a skill was written from.
  for (const [, source] of text.matchAll(/^ +- 'cookieMonsterDev\/kitchen:(.+)'$/gm)) {
    if (!existsSync(path.join(root, source))) problems.push(`${file}: no file ${source}`);
  }
}

if (problems.length > 0) {
  console.error([...new Set(problems)].join('\n'));
  process.exit(1);
}
console.log(`The links of ${pages.length} pages and ${documents.length} Markdown files are correct.`);

function check(link, base, source) {
  const url = new URL(link.replaceAll('&amp;', '&'), base);
  const target = localFile(url);
  if (target == null) {
    if (url.origin === new URL(SITE).origin) problems.push(`${source}: ${link} is outside of ${SITE}`);
    return;
  }
  if (!existsSync(target)) {
    problems.push(`${source}: ${link} does not exist`);
    return;
  }
  const anchor = decodeURIComponent(url.hash.slice(1));
  if (anchor !== '' && !anchorsOf(target).has(anchor)) problems.push(`${source}: ${link} has no such anchor`);
}

function localFile(url) {
  const address = decodeURIComponent(url.origin + url.pathname);
  if (address.startsWith(SITE)) {
    return path.join(output, address.slice(SITE.length), address.endsWith('/') ? 'index.html' : '');
  }
  if (FILE_ON_GITHUB.test(address)) return path.join(root, address.replace(FILE_ON_GITHUB, ''));
  return null;
}

function anchorsOf(file) {
  if (file.endsWith('.html')) return new Set([...read(file).matchAll(/\bid="([^"]+)"/g)].map(([, id]) => id));
  // GitHub makes them from the headings.
  return new Set(
    [...withoutCode(read(file)).matchAll(/^#+ (.+)$/gm)].map(([, heading]) =>
      heading
        .toLowerCase()
        .replaceAll(/[^\p{L}\p{N}\s_-]/gu, '')
        .replaceAll(' ', '-'),
    ),
  );
}

function attributeLinks(html) {
  return [...html.matchAll(/\b(?:href|src)="([^"<>]+)"/g)].map(([, link]) => link);
}

function markdownLinks(text) {
  const prose = withoutCode(text);
  return [...attributeLinks(prose), ...[...prose.matchAll(/\]\(([^)\s]+)\)/g)].map(([, link]) => link)];
}

function withoutCode(text) {
  return text.replaceAll(/^```[\s\S]*?^```/gm, '');
}

function read(file) {
  return readFileSync(file, 'utf8');
}
