#!/usr/bin/env node
// Smoke-tests a compiled Rust binary on its target platform to verify it executes cleanly
// (valid code signature, dynamic libraries present, matching architecture) before publishing.
//
// Usage: node .github/scripts/smoke-binary.mjs <app> <binary-path>
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const TIMEOUT_MS = 30_000;

export function runSmokeCheck(appName, binaryPath, { rootDir = ROOT } = {}) {
  if (!existsSync(binaryPath)) {
    throw new Error(`Binary not found: ${binaryPath}`);
  }
  if (process.platform !== 'win32') {
    chmodSync(binaryPath, 0o755);
  }

  // Allow an app to supply its own smoke test script.
  const customScript = path.join(rootDir, 'apps', appName, 'scripts', 'smoke-binary.sh');
  if (existsSync(customScript)) {
    const custom = spawnSync(customScript, [binaryPath], {
      cwd: rootDir,
      stdio: 'inherit',
      timeout: TIMEOUT_MS,
    });
    if (custom.error) throw custom.error;
    if (custom.status !== 0) {
      throw new Error(`${customScript} exited with ${String(custom.status)}`);
    }
    return;
  }

  // Default check: run the binary with a sentinel subcommand. Every kitchen server binary
  // starts cleanly and either prints its version/usage (status 0) or rejects the unknown command
  // with its own error message (status 1, never killed by a signal or dynamic-linker error 126/127).
  const result = spawnSync(binaryPath, ['--version'], {
    encoding: 'utf8',
    timeout: TIMEOUT_MS,
  });
  if (result.error) throw result.error;
  if (result.signal) {
    throw new Error(`${binaryPath} was terminated by signal ${result.signal}`);
  }
  if (result.status === 126 || result.status === 127) {
    throw new Error(`${binaryPath} failed to execute (exit ${result.status}): ${result.stderr}`);
  }

  const combined = `${result.stdout}\n${result.stderr}`.trim();
  if (result.status !== 0 && !combined.includes(appName)) {
    throw new Error(
      `${binaryPath} exited with ${String(result.status)} without identifying ${appName}:\n${combined}`,
    );
  }
}

function main() {
  const [appName, binaryPath] = process.argv.slice(2);
  if (!appName || !binaryPath) {
    console.error('Usage: node .github/scripts/smoke-binary.mjs <app> <binary-path>');
    process.exit(1);
  }
  runSmokeCheck(appName, path.resolve(binaryPath));
  console.log(`ok - ${appName} binary smoke check passed (${binaryPath})`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  main();
}
