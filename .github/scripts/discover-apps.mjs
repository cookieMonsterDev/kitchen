#!/usr/bin/env node
// Discovers every app under `apps/` from the workspace files on disk and derives path-filter rules
// and job matrices for CI and Release. Adding a new Rust app under `apps/<name>` needs no edit to
// ci.yml or release.yml, unless it has lock files of its own.
import { appendFileSync, existsSync, readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// The runner decides which glibc a Linux program needs at least. The documentation promises that of
// Ubuntu 24.04, so these runners are no `ubuntu-latest`.
export const DEFAULT_BINARY_TARGETS = [
  { target: 'x86_64-unknown-linux-gnu', os: 'linux', arch: 'amd64', runner: 'ubuntu-24.04', native: true },
  { target: 'aarch64-unknown-linux-gnu', os: 'linux', arch: 'arm64', runner: 'ubuntu-24.04-arm', native: true },
  { target: 'aarch64-apple-darwin', os: 'darwin', arch: 'arm64', runner: 'macos-latest', native: true },
  { target: 'x86_64-apple-darwin', os: 'darwin', arch: 'amd64', runner: 'macos-latest', native: false },
];

export const DEFAULT_E2E_MATRIX = [{ label: 'default', os: 'ubuntu-latest', arguments: '' }];

/** Reads `name` and `version` from the `[package]` table of a Cargo.toml string. */
export function parseCargoPackage(tomlText) {
  const packageSection = /(?:^|\r?\n)\[package\]\s*\r?\n([\s\S]*?)(?=\r?\n\[|$)/.exec(tomlText)?.[1] ?? '';
  const name = /^\s*name\s*=\s*"([^"]+)"/m.exec(packageSection)?.[1] ?? null;
  const version = /^\s*version\s*=\s*"([^"]+)"/m.exec(packageSection)?.[1] ?? null;
  return { name, version };
}

function readOptionalJson(filePath) {
  if (!existsSync(filePath)) return null;
  return JSON.parse(readFileSync(filePath, 'utf8'));
}

function hasGplSourcesStage(dockerfilePath) {
  if (!existsSync(dockerfilePath)) return false;
  return /^\s*FROM\s+.+\s+AS\s+gpl-sources\b/im.test(readFileSync(dockerfilePath, 'utf8'));
}

/**
 * Discovers all apps under `<rootDir>/apps/`.
 * Rust apps (those with `Cargo.toml`) come first in alphabetical order, followed by non-Rust apps
 * such as `sous-docs` so that docs releases always see freshly-updated crate versions.
 */
export function discoverApps(rootDir) {
  const appsRoot = path.join(rootDir, 'apps');
  if (!existsSync(appsRoot)) return [];

  const entries = readdirSync(appsRoot, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .sort((a, b) => a.localeCompare(b));

  const rustApps = [];
  const otherApps = [];

  for (const name of entries) {
    const dir = path.join('apps', name);
    const fullDir = path.join(rootDir, dir);
    const cargoPath = path.join(fullDir, 'Cargo.toml');
    const pkgJsonPath = path.join(fullDir, 'package.json');

    if (existsSync(cargoPath)) {
      const { name: cargoName, version } = parseCargoPackage(readFileSync(cargoPath, 'utf8'));
      if (cargoName !== name) {
        throw new Error(`${dir}/Cargo.toml package name ${JSON.stringify(cargoName)} does not match folder ${name}`);
      }
      if (!version) {
        throw new Error(`${dir}/Cargo.toml has no [package] version`);
      }

      const dockerfilePath = path.join(fullDir, 'Dockerfile');
      const hasDockerfile = existsSync(dockerfilePath);
      const hasGplSources = hasGplSourcesStage(dockerfilePath);

      const e2eScriptPath = path.join(fullDir, 'scripts', 'test-e2e.sh');
      const e2eMatrixPath = path.join(fullDir, 'scripts', 'e2e-matrix.json');
      const e2e = existsSync(e2eScriptPath) ? (readOptionalJson(e2eMatrixPath) ?? DEFAULT_E2E_MATRIX) : [];

      const overrides = readOptionalJson(path.join(fullDir, 'release.json')) ?? {};
      const release = {
        binaries: overrides.binaries ?? true,
        docker: overrides.docker ?? hasDockerfile,
        targets: overrides.targets ?? DEFAULT_BINARY_TARGETS,
      };

      rustApps.push({
        name,
        kind: 'rust',
        dir,
        version,
        hasDockerfile,
        hasGplSources,
        e2e,
        release,
      });
    } else if (existsSync(pkgJsonPath)) {
      const pkg = JSON.parse(readFileSync(pkgJsonPath, 'utf8'));
      otherApps.push({
        name,
        kind: name === 'sous-docs' ? 'docs' : 'node',
        dir,
        version: pkg.version ?? '0.0.0',
        hasDockerfile: false,
        hasGplSources: false,
        e2e: [],
        release: {
          binaries: false,
          docker: false,
          targets: [],
        },
      });
    }
  }

  return [...rustApps, ...otherApps];
}

/** Builds dorny/paths-filter YAML rules for CI. */
export function buildCiFilters(apps) {
  const lines = [
    'workspace:',
    "  - 'Cargo.toml'",
    "  - 'Cargo.lock'",
    "  - 'rust-toolchain.toml'",
    "  - '.cargo/**'",
    "  - '.github/workflows/ci.yml'",
    "  - '.github/scripts/**'",
  ];

  for (const app of apps) {
    if (app.kind !== 'rust') continue;
    lines.push(`app_${app.name}:`, `  - '${app.dir}/**'`);
  }

  lines.push(
    'docs:',
    "  - 'apps/sous-docs/**'",
    "  - 'apps/*/Cargo.toml'",
    "  - '**/*.md'",
    "  - '.github/actions/setup-sous-docs/**'",
    "  - '.github/workflows/ci.yml'",
    'security:',
    "  - 'Cargo.lock'",
    "  - 'apps/sous-docs/pnpm-lock.yaml'",
    "  - '.github/release/pnpm-lock.yaml'",
    "  - 'apps/sous-realtime/tests/sdk/pnpm-lock.yaml'",
    "  - 'apps/sous-realtime/tests/sdk/python/requirements.txt'",
    "  - '.github/workflows/ci.yml'",
    'ci_scripts:',
    "  - '.github/scripts/**'",
    "  - '.github/release/**'",
    "  - '.github/actions/**'",
    "  - '.github/workflows/ci.yml'",
  );

  return lines.join('\n');
}

/** Resolves which CI jobs and matrices should run from the event name and paths-filter matches. */
export function resolveCiPlan(apps, { eventName, changedKeys }) {
  const runAll = eventName === 'schedule' || eventName === 'workflow_dispatch';
  const changed = new Set(changedKeys);
  const rustWorkspaceChanged = runAll || changed.has('workspace');

  const rustApps = apps
    .filter((app) => app.kind === 'rust' && (rustWorkspaceChanged || changed.has(`app_${app.name}`)))
    .map((app) => app.name);

  const e2eMatrix = apps
    .filter((app) => app.kind === 'rust' && rustApps.includes(app.name))
    .flatMap((app) =>
      app.e2e.map((leg) => ({
        app: app.name,
        label: leg.label,
        os: leg.os,
        script: `${app.dir}/scripts/test-e2e.sh`,
        arguments: leg.arguments ?? '',
        // The folder of the pnpm project that the script needs, if any.
        pnpm: leg.pnpm ? `${app.dir}/${leg.pnpm}` : '',
      })),
    );

  const docs = runAll || changed.has('docs');
  const security = runAll || changed.has('security');
  const ciScripts = runAll || changed.has('ci_scripts');

  return {
    rustApps,
    hasRustChanges: rustApps.length > 0,
    e2eMatrix,
    hasE2e: e2eMatrix.length > 0,
    docs,
    security,
    ciScripts,
  };
}

/** Builds package list and dorny/paths-filter YAML rules for Release. */
export function buildReleaseFilters(apps) {
  const packages = apps.map((app) => app.name).join(' ');
  const filters = apps.map((app) => `${app.name}:\n  - '${app.dir}/**'`).join('\n');
  return { packages, filters };
}

function writeOutput(key, value) {
  const githubOutput = process.env.GITHUB_OUTPUT;
  if (!githubOutput) {
    throw new Error('GITHUB_OUTPUT is not set — run this inside a GitHub Actions step');
  }
  if (typeof value === 'string' && value.includes('\n')) {
    const delimiter = `EOF_${process.pid}_${key}`;
    appendFileSync(githubOutput, `${key}<<${delimiter}\n${value}\n${delimiter}\n`, 'utf8');
  } else {
    appendFileSync(githubOutput, `${key}=${String(value)}\n`, 'utf8');
  }
}

function main() {
  const mode = process.argv[2];
  const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
  const apps = discoverApps(rootDir);

  if (mode === '--ci-filters') {
    writeOutput('filters', buildCiFilters(apps));
    return;
  }

  if (mode === '--ci-plan') {
    const eventName = process.env.GITHUB_EVENT_NAME ?? 'pull_request';
    const rawChanges = process.env.FILTER_CHANGES ?? '[]';
    const changedKeys = rawChanges.trim() === '' ? [] : JSON.parse(rawChanges);
    const plan = resolveCiPlan(apps, { eventName, changedKeys });
    writeOutput('rust_apps', JSON.stringify(plan.rustApps));
    writeOutput('has_rust_changes', plan.hasRustChanges);
    writeOutput('e2e_matrix', JSON.stringify(plan.e2eMatrix));
    writeOutput('has_e2e', plan.hasE2e);
    writeOutput('docs', plan.docs);
    writeOutput('security', plan.security);
    writeOutput('ci_scripts', plan.ciScripts);
    return;
  }

  if (mode === '--release-filters') {
    const { packages, filters } = buildReleaseFilters(apps);
    writeOutput('packages', packages);
    writeOutput('filters', filters);
    return;
  }

  if (mode === '--json') {
    console.log(JSON.stringify(apps, null, 2));
    return;
  }

  console.error('Usage: node .github/scripts/discover-apps.mjs <--ci-filters|--ci-plan|--release-filters|--json>');
  process.exit(1);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  main();
}
