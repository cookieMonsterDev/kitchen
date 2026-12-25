#!/usr/bin/env node
// Expands the `releases` JSON from the release job into matrices for binary builds, binary
// publishing, Docker image builds, and Docker manifest/GPL publishing.
import { appendFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const DOCKER_ARCHES = [
  { arch: 'amd64', os: 'ubuntu-latest' },
  { arch: 'arm64', os: 'ubuntu-24.04-arm' },
];

export function planReleaseArtifacts(releases) {
  const binaryApps = [];
  const binaryMatrix = [];
  const dockerApps = [];
  const dockerMatrix = [];

  for (const rel of releases) {
    if (rel.kind !== 'rust') continue;

    if (rel.binaries && Array.isArray(rel.targets) && rel.targets.length > 0) {
      binaryApps.push({ app: rel.app, version: rel.version, tag: rel.tag });
      for (const target of rel.targets) {
        binaryMatrix.push({
          app: rel.app,
          version: rel.version,
          tag: rel.tag,
          target: target.target,
          os: target.os,
          arch: target.arch,
          runner: target.runner,
          native: Boolean(target.native),
        });
      }
    }

    if (rel.docker) {
      dockerApps.push({
        app: rel.app,
        version: rel.version,
        tag: rel.tag,
        hasGplSources: Boolean(rel.hasGplSources),
      });
      for (const leg of DOCKER_ARCHES) {
        dockerMatrix.push({
          app: rel.app,
          version: rel.version,
          tag: rel.tag,
          arch: leg.arch,
          os: leg.os,
        });
      }
    }
  }

  return {
    binaryApps,
    binaryMatrix,
    hasBinaries: binaryMatrix.length > 0,
    dockerApps,
    dockerMatrix,
    hasDocker: dockerMatrix.length > 0,
  };
}

function main() {
  const githubOutput = process.env.GITHUB_OUTPUT;
  if (!githubOutput) {
    throw new Error('GITHUB_OUTPUT is not set — run this inside a GitHub Actions step');
  }

  const raw = process.env.RELEASES ?? '[]';
  const releases = raw.trim() === '' ? [] : JSON.parse(raw);
  const plan = planReleaseArtifacts(releases);

  const outputs = [
    ['binary_apps', JSON.stringify(plan.binaryApps)],
    ['binary_matrix', JSON.stringify(plan.binaryMatrix)],
    ['has_binaries', String(plan.hasBinaries)],
    ['docker_apps', JSON.stringify(plan.dockerApps)],
    ['docker_matrix', JSON.stringify(plan.dockerMatrix)],
    ['has_docker', String(plan.hasDocker)],
  ];
  for (const [key, value] of outputs) {
    appendFileSync(githubOutput, `${key}=${value}\n`, 'utf8');
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  main();
}
