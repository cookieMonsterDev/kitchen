// Writes the files of a Cargo workspace for the tests.
import { mkdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';

/**
 * Writes the `Cargo.toml` of each crate and one `Cargo.lock`. `crates` has the dependencies of each
 * by its folder, such as `{ 'packages/http': ['kitchen-config'] }`.
 */
export function writeWorkspace(root, crates) {
  const stanzas = Object.entries(crates).map(([dir, dependencies]) => {
    const folder = path.basename(dir);
    const name = dir.startsWith('packages/') ? `kitchen-${folder}` : folder;
    mkdirSync(path.join(root, dir), { recursive: true });
    writeFileSync(path.join(root, dir, 'Cargo.toml'), `[package]\nname = "${name}"\nversion = "0.1.0"\n`);
    const list = dependencies.map((dependency) => ` "${dependency}",\n`).join('');
    return `[[package]]\nname = "${name}"\nversion = "0.1.0"\ndependencies = [\n${list}]\n`;
  });
  writeFileSync(path.join(root, 'Cargo.lock'), stanzas.join('\n'));
}
