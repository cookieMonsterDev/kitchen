import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { pathToFileURL } from 'node:url';
import semanticRelease from 'semantic-release';
import { createReleaseConfig, formatArtifactsNotes } from './create-config.mjs';
import { filterCommitsForApp } from './only-app-commits.mjs';
import {
  prepareAppVersion,
  updateCargoLock,
  updateCargoToml,
  updatePackageJson,
  updateSkillFile,
} from './prepare-app.mjs';

function withTempDir(fn) {
  const dir = mkdtempSync(path.join(tmpdir(), 'kitchen-release-test-'));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

describe('filterCommitsForApp', () => {
  it('includes only commits touching the exact app directory', () => {
    const commits = [
      { hash: 'aaa', subject: 'feat(sous-files): add healthcheck' },
      { hash: 'bbb', subject: 'feat(sous-files-extra): sibling name trap' },
      { hash: 'ccc', subject: 'docs(sous-docs): update intro' },
      { hash: 'ddd', subject: 'fix(sous-files): handle empty body' },
    ];
    const filesByHash = {
      aaa: ['apps/sous-files/src/main.rs'],
      bbb: ['apps/sous-files-extra/src/main.rs'],
      ccc: ['apps/sous-docs/src/pages/index.astro'],
      ddd: ['Cargo.lock', 'apps/sous-files/Cargo.toml'],
    };

    const filtered = filterCommitsForApp(commits, 'apps/sous-files', {
      getFiles: (hash) => filesByHash[hash] ?? [],
    });
    assert.deepEqual(
      filtered.map((c) => c.hash),
      ['aaa', 'ddd'],
    );
  });
});

describe('version file updaters', () => {
  it('updates only [package].version in Cargo.toml', () => {
    const input = [
      '[package]',
      'name = "sous-files"',
      'version = "0.1.0"',
      'edition.workspace = true',
      '',
      '[dependencies]',
      'axum = { version = "0.8.9" }',
    ].join('\n');

    const output = updateCargoToml(input, '1.2.3');
    assert.match(output, /\[package\]\nname = "sous-files"\nversion = "1\.2\.3"/);
    assert.match(output, /axum = \{ version = "0\.8\.9" \}/);
  });

  it('updates only the workspace [[package]] stanza in Cargo.lock', () => {
    const input = [
      '[[package]]',
      'name = "sous-files"',
      'version = "0.1.0"',
      'source = "registry+https://github.com/rust-lang/crates.io-index"',
      '',
      '[[package]]',
      'name = "sous-files"',
      'version = "0.1.0"',
      'dependencies = [',
      ' "anyhow",',
      ']',
      '',
      '[[package]]',
      'name = "other"',
      'version = "0.1.0"',
    ].join('\n');

    const output = updateCargoLock(input, 'sous-files', '1.0.0');
    // Registry entry stays untouched; workspace entry is updated.
    assert.match(output, /name = "sous-files"\nversion = "0\.1\.0"\nsource = "registry/);
    assert.match(output, /name = "sous-files"\nversion = "1\.0\.0"\ndependencies = \[/);
    assert.match(output, /name = "other"\nversion = "0\.1\.0"/);
  });

  it('updates library_version in SKILL.md frontmatter without touching body', () => {
    const input = [
      '---',
      'name: sous-files',
      'metadata:',
      "  library: 'sous-files'",
      "  library_version: '0.1.0'",
      '---',
      '',
      "Example: library_version: '0.1.0' in docs",
    ].join('\n');

    const output = updateSkillFile(input, '1.4.0');
    assert.match(output, /library_version: '1\.4\.0'\n---/);
    assert.match(output, /Example: library_version: '0\.1\.0' in docs/);
  });

  it('updates version in package.json', () => {
    const input = '{\n  "name": "sous-docs",\n  "version": "0.0.0"\n}\n';
    assert.equal(updatePackageJson(input, '1.0.0'), '{\n  "name": "sous-docs",\n  "version": "1.0.0"\n}\n');
  });

  it('prepareAppVersion updates Cargo.toml, Cargo.lock, and all SKILL.md files for a Rust app', () => {
    withTempDir((root) => {
      mkdirSync(path.join(root, 'apps/sous-files/skills/core'), { recursive: true });
      writeFileSync(
        path.join(root, 'apps/sous-files/Cargo.toml'),
        '[package]\nname = "sous-files"\nversion = "0.1.0"\n',
      );
      writeFileSync(
        path.join(root, 'Cargo.lock'),
        '[[package]]\nname = "sous-files"\nversion = "0.1.0"\n',
      );
      writeFileSync(
        path.join(root, 'apps/sous-files/skills/core/SKILL.md'),
        "---\nname: core\nmetadata:\n  library_version: '0.1.0'\n---\n",
      );

      const modified = prepareAppVersion(
        root,
        { name: 'sous-files', kind: 'rust', dir: 'apps/sous-files' },
        '1.0.0',
      );

      assert.deepEqual(modified, [
        'apps/sous-files/Cargo.toml',
        'Cargo.lock',
        'apps/sous-files/skills/core/SKILL.md',
      ]);
      assert.match(readFileSync(path.join(root, 'apps/sous-files/Cargo.toml'), 'utf8'), /version = "1\.0\.0"/);
      assert.match(readFileSync(path.join(root, 'Cargo.lock'), 'utf8'), /version = "1\.0\.0"/);
      assert.match(
        readFileSync(path.join(root, 'apps/sous-files/skills/core/SKILL.md'), 'utf8'),
        /library_version: '1\.0\.0'/,
      );
    });
  });
});

describe('formatArtifactsNotes', () => {
  it('renders Docker, binary, and GPL lines according to app capabilities', () => {
    const withAll = formatArtifactsNotes(
      { name: 'sous-files', release: { docker: true, binaries: true }, hasGplSources: true },
      '1.0.0',
    );
    assert.match(withAll, /ghcr\.io\/cookiemonsterdev\/sous-files:1\.0\.0/);
    assert.match(withAll, /sous-files_1\.0\.0_<os>_<arch>\.tar\.gz/);
    assert.match(withAll, /GPL sources/);

    const docs = formatArtifactsNotes(
      { name: 'sous-docs', release: { docker: false, binaries: false }, hasGplSources: false },
      '1.0.0',
    );
    assert.equal(docs, '');
  });
});

describe('semantic-release integration (dry-run)', () => {
  it('scopes commits per app, starts at 1.0.0 without a tag and computes independent versions', async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'kitchen-sr-integration-'));
    try {
      const originDir = path.join(dir, 'origin.git');
      const workDir = path.join(dir, 'work');
      mkdirSync(originDir);
      mkdirSync(workDir);

      const git = (args, cwd = workDir) =>
        execFileSync('git', args, {
          cwd,
          env: {
            ...process.env,
            GIT_AUTHOR_NAME: 'Test',
            GIT_AUTHOR_EMAIL: 'test@example.com',
            GIT_COMMITTER_NAME: 'Test',
            GIT_COMMITTER_EMAIL: 'test@example.com',
          },
          stdio: 'pipe',
        });

      git(['init', '--bare', '--initial-branch=master'], originDir);
      git(['init', '--initial-branch=master']);
      git(['remote', 'add', 'origin', pathToFileURL(originDir).href]);

      mkdirSync(path.join(workDir, 'apps/sous-files'), { recursive: true });
      mkdirSync(path.join(workDir, 'apps/sous-realtime'), { recursive: true });
      writeFileSync(
        path.join(workDir, 'apps/sous-files/Cargo.toml'),
        '[package]\nname = "sous-files"\nversion = "0.1.0"\n',
      );
      writeFileSync(
        path.join(workDir, 'apps/sous-realtime/Cargo.toml'),
        '[package]\nname = "sous-realtime"\nversion = "0.1.0"\n',
      );
      git(['add', '.']);
      git(['commit', '-m', 'feat(sous-files): initial upload server']);
      git(['push', '-u', 'origin', 'master']);

      // Tag an initial release of sous-files so the next commit increments cleanly.
      git(['tag', 'sous-files-v1.0.0']);
      git(['push', 'origin', 'sous-files-v1.0.0']);

      // Commit touching ONLY sous-realtime (must NOT trigger a sous-files release).
      writeFileSync(path.join(workDir, 'apps/sous-realtime/README.md'), '# realtime\n');
      git(['add', 'apps/sous-realtime/README.md']);
      git(['commit', '-m', 'feat(sous-realtime): add realtime server']);
      git(['push', 'origin', 'master']);

      const sousFilesApp = {
        name: 'sous-files',
        kind: 'rust',
        dir: 'apps/sous-files',
        hasGplSources: true,
        release: { docker: true, binaries: true },
      };
      const sousRealtimeApp = {
        name: 'sous-realtime',
        kind: 'rust',
        dir: 'apps/sous-realtime',
        hasGplSources: false,
        release: { docker: true, binaries: true },
      };

      const silentStreams = {
        stdout: { write() {} },
        stderr: { write() {} },
      };

      // Scrub CI environment variables so env-ci reads the temp git repo's `master` branch
      // instead of the outer GitHub Actions PR context.
      const cleanEnv = Object.fromEntries(
        Object.entries(process.env).filter(
          ([key]) => key !== 'CI' && !key.startsWith('GITHUB_') && !key.startsWith('ACTIONS_'),
        ),
      );

      // Omit @semantic-release/github verifyConditions (which requires a GitHub token) in offline test.
      const stripGithub = (cfg) => ({
        ...cfg,
        plugins: cfg.plugins.filter((p) => !(Array.isArray(p) && p[0] === '@semantic-release/github')),
      });

      const dryRunRelease = (app) =>
        semanticRelease(
          { ...stripGithub(createReleaseConfig(workDir, app)), dryRun: true, ci: false },
          { cwd: workDir, env: cleanEnv, ...silentStreams },
        );

      const noFilesRelease = await dryRunRelease(sousFilesApp);
      assert.equal(noFilesRelease, false, 'sous-files should not release when only sous-realtime changed');

      const realtimeRelease = await dryRunRelease(sousRealtimeApp);
      assert.ok(realtimeRelease, 'sous-realtime should release');
      assert.equal(realtimeRelease.nextRelease.version, '1.0.0');
      assert.equal(realtimeRelease.nextRelease.gitTag, 'sous-realtime-v1.0.0');
      assert.match(realtimeRelease.nextRelease.notes, /add realtime server/);
      assert.match(realtimeRelease.nextRelease.notes, /ghcr\.io\/cookiemonsterdev\/sous-realtime:1\.0\.0/);

      // The first release of the documentation site is 1.0.0 too, even from a patch-level commit.
      mkdirSync(path.join(workDir, 'apps/sous-docs'));
      writeFileSync(path.join(workDir, 'apps/sous-docs/package.json'), '{\n  "version": "0.0.0"\n}\n');
      git(['add', 'apps/sous-docs']);
      git(['commit', '-m', 'docs(sous-docs): add introduction']);
      git(['push', 'origin', 'master']);

      const sousDocsApp = {
        name: 'sous-docs',
        kind: 'docs',
        dir: 'apps/sous-docs',
        hasGplSources: false,
        release: { docker: false, binaries: false },
      };
      const docsRelease = await dryRunRelease(sousDocsApp);
      assert.ok(docsRelease, 'sous-docs should release');
      assert.equal(docsRelease.nextRelease.gitTag, 'sous-docs-v1.0.0');

      // Now add a fix to sous-files and verify it bumps to 1.0.1.
      writeFileSync(path.join(workDir, 'apps/sous-files/README.md'), '# files\n');
      git(['add', 'apps/sous-files/README.md']);
      git(['commit', '-m', 'fix(sous-files): handle truncated upload']);
      git(['push', 'origin', 'master']);

      const filesPatch = await dryRunRelease(sousFilesApp);
      assert.ok(filesPatch, 'sous-files should release patch');
      assert.equal(filesPatch.nextRelease.version, '1.0.1');
      assert.equal(filesPatch.nextRelease.gitTag, 'sous-files-v1.0.1');
      assert.match(filesPatch.nextRelease.notes, /handle truncated upload/);
      assert.doesNotMatch(filesPatch.nextRelease.notes, /add realtime server/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
