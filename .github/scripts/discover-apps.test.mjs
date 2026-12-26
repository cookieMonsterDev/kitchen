import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath } from 'node:url';
import {
  DEFAULT_BINARY_TARGETS,
  buildCiFilters,
  buildReleaseFilters,
  discoverApps,
  parseCargoPackage,
  resolveCiPlan,
} from './discover-apps.mjs';
import { archiveFileName, packageBinary } from './package-binary.mjs';
import { planReleaseArtifacts } from './plan-release-artifacts.mjs';
import { runSmokeCheck } from './smoke-binary.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');

function withTempDir(fn) {
  const dir = mkdtempSync(path.join(tmpdir(), 'kitchen-ci-test-'));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

describe('parseCargoPackage', () => {
  it('reads name and version only from [package], ignoring dependencies', () => {
    const toml = [
      '[package]',
      'name = "sous-realtime"',
      'version = "0.2.0"',
      '',
      '[dependencies]',
      'serde = { version = "1.0.0" }',
    ].join('\n');
    assert.deepEqual(parseCargoPackage(toml), { name: 'sous-realtime', version: '0.2.0' });
  });

  it('handles a Cargo.toml with only a [package] table', () => {
    const toml = '[package]\nname = "sous-links"\nversion = "0.1.0"\n';
    assert.deepEqual(parseCargoPackage(toml), { name: 'sous-links', version: '0.1.0' });
  });
});

describe('discoverApps', () => {
  it('discovers every app in this repository', () => {
    const apps = discoverApps(REPO_ROOT);
    assert.deepEqual(
      apps.map((a) => a.name),
      ['sous-files', 'sous-realtime', 'sous-docs'],
    );
    const [files, realtime, docs] = apps;
    assert.equal(files.kind, 'rust');
    assert.equal(files.hasDockerfile, true);
    assert.equal(files.hasGplSources, true);
    assert.equal(files.e2e.length, 4);
    assert.equal(files.release.binaries, true);
    assert.equal(files.release.docker, true);
    assert.equal(files.release.targets.length, DEFAULT_BINARY_TARGETS.length);

    assert.equal(realtime.kind, 'rust');
    assert.equal(realtime.hasDockerfile, true);
    assert.equal(realtime.hasGplSources, false);
    assert.equal(realtime.e2e.length, 4);
    assert.equal(realtime.release.binaries, true);
    assert.equal(realtime.release.docker, true);

    assert.equal(docs.kind, 'docs');
    assert.equal(docs.release.binaries, false);
    assert.equal(docs.release.docker, false);
  });

  it('auto-discovers future Rust apps with optional Dockerfile, E2E, and release overrides', () => {
    withTempDir((root) => {
      // App 1: minimal Rust app (no Dockerfile, no E2E)
      mkdirSync(path.join(root, 'apps/sous-links'), { recursive: true });
      writeFileSync(
        path.join(root, 'apps/sous-links/Cargo.toml'),
        '[package]\nname = "sous-links"\nversion = "0.1.0"\n',
      );

      // App 2: Rust app with MIT-only Dockerfile, default E2E script, and custom release.json
      mkdirSync(path.join(root, 'apps/sous-realtime/scripts'), { recursive: true });
      writeFileSync(
        path.join(root, 'apps/sous-realtime/Cargo.toml'),
        '[package]\nname = "sous-realtime"\nversion = "0.3.0"\n',
      );
      writeFileSync(path.join(root, 'apps/sous-realtime/Dockerfile'), 'FROM scratch\n');
      writeFileSync(path.join(root, 'apps/sous-realtime/scripts/test-e2e.sh'), '#!/bin/sh\n');
      writeFileSync(
        path.join(root, 'apps/sous-realtime/release.json'),
        JSON.stringify({ binaries: true, docker: true }),
      );

      // Docs app
      mkdirSync(path.join(root, 'apps/sous-docs'), { recursive: true });
      writeFileSync(
        path.join(root, 'apps/sous-docs/package.json'),
        JSON.stringify({ name: 'sous-docs', version: '0.0.0' }),
      );

      const apps = discoverApps(root);
      assert.deepEqual(
        apps.map((a) => a.name),
        ['sous-links', 'sous-realtime', 'sous-docs'],
      );

      assert.equal(apps[0].hasDockerfile, false);
      assert.equal(apps[0].release.docker, false);
      assert.equal(apps[0].release.binaries, true);
      assert.deepEqual(apps[0].e2e, []);

      assert.equal(apps[1].hasDockerfile, true);
      assert.equal(apps[1].hasGplSources, false);
      assert.equal(apps[1].e2e.length, 1);
      assert.equal(apps[1].e2e[0].label, 'default');
    });
  });
});

describe('DEFAULT_BINARY_TARGETS', () => {
  it('builds Linux programs for the glibc of Ubuntu 24.04', () => {
    const linux = DEFAULT_BINARY_TARGETS.filter((target) => target.os === 'linux');
    assert.deepEqual(
      linux.map((target) => target.runner),
      ['ubuntu-24.04', 'ubuntu-24.04-arm'],
    );
  });
});

describe('resolveCiPlan', () => {
  const apps = [
    {
      name: 'sous-files',
      kind: 'rust',
      dir: 'apps/sous-files',
      e2e: [{ label: 'program, SQLite', os: 'ubuntu-latest', arguments: '' }],
    },
    {
      name: 'sous-realtime',
      kind: 'rust',
      dir: 'apps/sous-realtime',
      e2e: [{ label: 'default', os: 'ubuntu-latest', arguments: '', pnpm: 'tests/sdk' }],
    },
    {
      name: 'sous-docs',
      kind: 'docs',
      dir: 'apps/sous-docs',
      e2e: [],
    },
  ];

  it('runs only docs when only docs changed in a PR', () => {
    const plan = resolveCiPlan(apps, { eventName: 'pull_request', changedKeys: ['docs'] });
    assert.deepEqual(plan.rustApps, []);
    assert.equal(plan.hasRustChanges, false);
    assert.deepEqual(plan.e2eMatrix, []);
    assert.equal(plan.hasE2e, false);
    assert.equal(plan.docs, true);
    assert.equal(plan.security, false);
    assert.equal(plan.ciScripts, false);
  });

  it('runs only sous-realtime when only sous-realtime changed in a PR', () => {
    const plan = resolveCiPlan(apps, { eventName: 'pull_request', changedKeys: ['app_sous-realtime'] });
    assert.deepEqual(plan.rustApps, ['sous-realtime']);
    assert.equal(plan.hasRustChanges, true);
    assert.deepEqual(plan.e2eMatrix, [
      {
        app: 'sous-realtime',
        label: 'default',
        os: 'ubuntu-latest',
        script: 'apps/sous-realtime/scripts/test-e2e.sh',
        arguments: '',
        pnpm: 'apps/sous-realtime/tests/sdk',
      },
    ]);
    assert.equal(plan.docs, false);
    assert.equal(plan.security, false);
  });

  it('runs all Rust apps when shared workspace files change', () => {
    const plan = resolveCiPlan(apps, { eventName: 'pull_request', changedKeys: ['workspace', 'security'] });
    assert.deepEqual(plan.rustApps, ['sous-files', 'sous-realtime']);
    assert.equal(plan.e2eMatrix.length, 2);
    assert.equal(plan.security, true);
    assert.equal(plan.docs, false);
  });

  it('runs every check on schedule and workflow_dispatch', () => {
    for (const eventName of ['schedule', 'workflow_dispatch']) {
      const plan = resolveCiPlan(apps, { eventName, changedKeys: [] });
      assert.deepEqual(plan.rustApps, ['sous-files', 'sous-realtime']);
      assert.equal(plan.e2eMatrix.length, 2);
      assert.equal(plan.docs, true);
      assert.equal(plan.security, true);
      assert.equal(plan.ciScripts, true);
    }
  });

  it('generates valid CI and Release filter rules', () => {
    const ciFilters = buildCiFilters(apps);
    assert.match(ciFilters, /app_sous-files:\n {2}- 'apps\/sous-files\/\*\*'/);
    assert.match(ciFilters, /app_sous-realtime:\n {2}- 'apps\/sous-realtime\/\*\*'/);

    const rel = buildReleaseFilters(apps);
    assert.equal(rel.packages, 'sous-files sous-realtime sous-docs');
    assert.match(rel.filters, /sous-realtime:\n {2}- 'apps\/sous-realtime\/\*\*'/);
  });
});

describe('planReleaseArtifacts', () => {
  it('builds binary and Docker matrices only for Rust apps with those enabled', () => {
    const plan = planReleaseArtifacts([
      {
        app: 'sous-files',
        version: '1.0.0',
        tag: 'sous-files-v1.0.0',
        kind: 'rust',
        docker: true,
        binaries: true,
        hasGplSources: true,
        targets: DEFAULT_BINARY_TARGETS,
      },
      {
        app: 'sous-docs',
        version: '1.0.0',
        tag: 'sous-docs-v1.0.0',
        kind: 'docs',
        docker: false,
        binaries: false,
        hasGplSources: false,
        targets: [],
      },
    ]);

    assert.equal(plan.hasBinaries, true);
    assert.equal(plan.binaryApps.length, 1);
    assert.equal(plan.binaryMatrix.length, DEFAULT_BINARY_TARGETS.length);
    assert.equal(plan.hasDocker, true);
    assert.equal(plan.dockerApps.length, 1);
    assert.equal(plan.dockerApps[0].hasGplSources, true);
    assert.equal(plan.dockerMatrix.length, 2);
  });
});

describe('packageBinary and runSmokeCheck', () => {
  it('packages a Centrifugo-style tar.gz archive with binary, LICENSE, README, and CHANGELOG', () => {
    assert.equal(archiveFileName('sous-files', '1.2.3', 'linux', 'amd64'), 'sous-files_1.2.3_linux_amd64.tar.gz');
    assert.equal(archiveFileName('sous-files', '1.2.3', 'windows', 'amd64'), 'sous-files_1.2.3_windows_amd64.zip');

    withTempDir((root) => {
      mkdirSync(path.join(root, 'apps/sous-demo'), { recursive: true });
      writeFileSync(path.join(root, 'LICENSE'), 'MIT\n');
      writeFileSync(path.join(root, 'apps/sous-demo/README.md'), '# sous-demo\n');
      writeFileSync(path.join(root, 'apps/sous-demo/CHANGELOG.md'), '# Changelog\n');

      const binPath = path.join(root, 'sous-demo');
      writeFileSync(binPath, '#!/bin/sh\necho "sous-demo: unknown command" >&2\nexit 1\n');
      chmodSync(binPath, 0o755);

      runSmokeCheck('sous-demo', binPath, { rootDir: root });

      const outDir = path.join(root, 'out');
      const archive = packageBinary({
        rootDir: root,
        app: 'sous-demo',
        version: '1.0.0',
        os: 'linux',
        arch: 'amd64',
        binaryPath: binPath,
        outDir,
      });

      const list = spawnSync('tar', ['-tzf', archive], { encoding: 'utf8' });
      assert.equal(list.status, 0);
      assert.deepEqual(list.stdout.trim().split('\n').sort(), ['CHANGELOG.md', 'LICENSE', 'README.md', 'sous-demo']);
    });
  });

  it('fails smoke check when a binary exits with an unexpected unrelated error', () => {
    withTempDir((root) => {
      const binPath = path.join(root, 'broken');
      writeFileSync(binPath, '#!/bin/sh\necho "unrelated crash" >&2\nexit 2\n');
      chmodSync(binPath, 0o755);

      assert.throws(() => runSmokeCheck('sous-demo', binPath, { rootDir: root }), /without identifying sous-demo/);
    });
  });
});
