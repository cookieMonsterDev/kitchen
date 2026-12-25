#!/usr/bin/env node
// Runs semantic-release for every changed app discovered under `apps/`.
// Usage:
//   RELEASE_CHANGES='{"sous-files":true}' node .github/release/release-chain.mjs [--dry-run]
//   node .github/release/release-chain.mjs --app sous-files --dry-run
import { appendFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import semanticRelease from 'semantic-release';
import { discoverApps } from '../scripts/discover-apps.mjs';
import { createReleaseConfig } from './create-config.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');

function writeGithubOutputs(releasedApps) {
  const githubOutput = process.env.GITHUB_OUTPUT;
  if (!githubOutput) return;
  appendFileSync(githubOutput, `released=${releasedApps.length > 0}\n`, 'utf8');
  appendFileSync(githubOutput, `releases=${JSON.stringify(releasedApps)}\n`, 'utf8');
}

function pullMaster(env) {
  const result = spawnSync('git', ['pull', '--ff-only', 'origin', 'master'], {
    cwd: ROOT,
    stdio: 'inherit',
    env,
  });
  if (result.status !== 0) {
    throw new Error(`git pull --ff-only origin master exited with ${String(result.status)}`);
  }
}

async function main() {
  const { values } = parseArgs({
    options: {
      'dry-run': { type: 'boolean', default: false },
      app: { type: 'string', multiple: true },
    },
  });

  const dryRun = values['dry-run'];
  const apps = discoverApps(ROOT);
  const selectedApps =
    values.app && values.app.length > 0
      ? Object.fromEntries(values.app.map((name) => [name, true]))
      : JSON.parse(process.env.RELEASE_CHANGES ?? '{}');

  // Keep tokens isolated: semantic-release prefers GIT_CREDENTIALS for git pushes and uses
  // GITHUB_TOKEN for the GitHub Releases API.
  const { RELEASE_TOKEN: releaseToken, GITHUB_TOKEN: githubToken, ...baseEnv } = process.env;
  const releaseEnv = {
    ...baseEnv,
    ...(githubToken && { GITHUB_TOKEN: githubToken }),
    ...(releaseToken && { GIT_CREDENTIALS: `x-access-token:${releaseToken}` }),
  };

  const repoOwner = process.env.GITHUB_REPOSITORY_OWNER || 'cookiemonsterdev';
  const releasedApps = [];

  try {
    for (const app of apps) {
      if (!selectedApps[app.name]) continue;

      console.log(`::group::release ${app.name}`);

      if (!dryRun && releasedApps.length > 0) {
        pullMaster(baseEnv);
      }

      const config = createReleaseConfig(ROOT, app, { repoOwner });
      const result = await semanticRelease(
        {
          ...config,
          dryRun,
          // Allow running local `--dry-run` outside CI without needing `--no-ci`.
          ...(dryRun && !process.env.CI ? { ci: false } : {}),
        },
        { cwd: ROOT, env: releaseEnv },
      );

      if (result) {
        releasedApps.push({
          app: app.name,
          version: result.nextRelease.version,
          tag: result.nextRelease.gitTag,
          kind: app.kind,
          docker: app.release.docker,
          binaries: app.release.binaries,
          hasGplSources: app.hasGplSources,
          targets: app.release.targets,
        });
      }

      console.log('::endgroup::');
    }

    if (releasedApps.length === 0) {
      console.log('No releasable commits for changed apps.');
    }

    writeGithubOutputs(releasedApps);
  } catch (error) {
    // Still report any earlier apps that succeeded so downstream artifact publishing runs for them.
    writeGithubOutputs(releasedApps);
    console.error(error);
    process.exit(1);
  }
}

await main();
