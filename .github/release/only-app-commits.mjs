// Filters semantic-release commits down to those that modified at least one file inside a given
// app directory (e.g. `apps/sous-files`). Works for Rust crates and Node apps alike — no
// per-app package.json required.
import { execFileSync } from 'node:child_process';
import path from 'node:path';

/** Returns the repo-relative files modified by a single git commit. */
export function gitCommitFiles(hash, cwd) {
  const output = execFileSync(
    'git',
    ['diff-tree', '--no-commit-id', '--name-only', '-r', '--root', hash],
    { cwd, encoding: 'utf8' },
  );
  return output
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean);
}

/**
 * Returns only commits that touched at least one file inside `appDir` (repo-relative, e.g.
 * `apps/sous-files`). `getFiles` can be injected in tests.
 */
export function filterCommitsForApp(commits, appDir, { cwd, getFiles = gitCommitFiles, cache = new Map() } = {}) {
  const normalizedPrefix = appDir.replace(/\\/g, '/').replace(/\/+$/, '') + '/';

  return commits.filter((commit) => {
    let files = cache.get(commit.hash);
    if (files === undefined) {
      files = getFiles(commit.hash, cwd).map((file) => path.posix.normalize(file.replace(/\\/g, '/')));
      cache.set(commit.hash, files);
    }
    return files.some((file) => file.startsWith(normalizedPrefix));
  });
}
