import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

const DOCS = new URL('../../../../sous-docs/src/content/docs/sous-realtime/', import.meta.url);

/** A function that a page of the documentation shows, as an app would copy it. */
export async function exampleOf(page, name) {
  const text = await readFile(new URL(page, DOCS), 'utf8');
  const examples = [...text.matchAll(/^```js\n(.*?)^```$/gms)].map(([, code]) => code);
  const example = examples.find((example) => new RegExp(`^export (async )?function ${name}\\(`, 'm').test(example));
  assert.ok(example, `${page} shows no function ${name}`);
  // The names of packages mean nothing in a module without a file.
  const code = example.replace(/ from "(.+)"/, (_, name) => ` from "${import.meta.resolve(name)}"`);
  const module = await import(`data:text/javascript,${encodeURIComponent(code)}`);
  return module[name];
}
