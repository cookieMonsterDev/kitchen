#!/usr/bin/env node
// Packages a compiled Rust binary into a Centrifugo-style release archive:
//   <app>_<version>_<os>_<arch>.tar.gz  (or .zip on windows)
// containing the binary, LICENSE, and the app's README.md and CHANGELOG.md (when present).
//
// Usage: node .github/scripts/package-binary.mjs <app> <version> <os> <arch> <binary-path> <out-dir>
import { spawnSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');

export function archiveFileName(app, version, os, arch) {
  const ext = os === 'windows' ? 'zip' : 'tar.gz';
  return `${app}_${version}_${os}_${arch}.${ext}`;
}

export function packageBinary({ rootDir = ROOT, app, version, os, arch, binaryPath, outDir }) {
  if (!existsSync(binaryPath)) {
    throw new Error(`Binary not found: ${binaryPath}`);
  }

  mkdirSync(outDir, { recursive: true });
  const stageDir = mkdtempSync(path.join(tmpdir(), `${app}-archive-`));
  const archiveName = archiveFileName(app, version, os, arch);
  const archivePath = path.join(outDir, archiveName);

  try {
    const binName = os === 'windows' ? `${app}.exe` : app;
    const stagedBin = path.join(stageDir, binName);
    copyFileSync(binaryPath, stagedBin);
    if (os !== 'windows') {
      chmodSync(stagedBin, 0o755);
    }

    const extraFiles = [
      [path.join(rootDir, 'LICENSE'), 'LICENSE'],
      [path.join(rootDir, 'apps', app, 'README.md'), 'README.md'],
      [path.join(rootDir, 'apps', app, 'CHANGELOG.md'), 'CHANGELOG.md'],
    ];
    const stagedFiles = [binName];
    for (const [source, destName] of extraFiles) {
      if (existsSync(source)) {
        copyFileSync(source, path.join(stageDir, destName));
        stagedFiles.push(destName);
      }
    }

    const result =
      os === 'windows'
        ? spawnSync('zip', ['-j', archivePath, ...stagedFiles.map((f) => path.join(stageDir, f))], {
            stdio: 'inherit',
          })
        : spawnSync('tar', ['-czf', archivePath, '-C', stageDir, ...stagedFiles], {
            stdio: 'inherit',
          });

    if (result.error) throw result.error;
    if (result.status !== 0) {
      throw new Error(`Archiving ${archiveName} exited with ${String(result.status)}`);
    }
    return archivePath;
  } finally {
    rmSync(stageDir, { recursive: true, force: true });
  }
}

function main() {
  const [app, version, os, arch, binaryPath, outDir] = process.argv.slice(2);
  if (!app || !version || !os || !arch || !binaryPath || !outDir) {
    console.error(
      'Usage: node .github/scripts/package-binary.mjs <app> <version> <os> <arch> <binary-path> <out-dir>',
    );
    process.exit(1);
  }
  const archive = packageBinary({
    app,
    version,
    os,
    arch,
    binaryPath: path.resolve(binaryPath),
    outDir: path.resolve(outDir),
  });
  console.log(`Packaged ${archive}`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  main();
}
