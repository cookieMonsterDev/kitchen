// Runs the tests with the official SDKs against one server:
//
//   SERVER=centrifugo node run.js
//   SERVER=sous-realtime node run.js                               target/debug/sous-realtime
//   SERVER=sous-realtime TEST_IMAGE=sous-realtime:test node run.js
//
// With `TEST_REDIS_URL`, sous-realtime shares everything through this Redis or Valkey, and `TEST_NODES`
// says how many nodes it has. Clients and requests then get them in turns.
//
// Arguments choose test files, such as `javascript/recovery.test.js` or `python/test_api.py`.

import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, readdirSync } from 'node:fs';
import { basename } from 'node:path';
import process, { argv, chdir, env, exit } from 'node:process';

import { startBackend } from './support/backend.js';
import { API_KEY, ASKING, MAIN, STRICT, TOKEN_SECRET } from './support/configuration.js';
import * as server from './support/server.js';

env.SDK_TESTS_RUN = server.RUN;
// The SDKs would ask a proxy of the environment even for this host.
env.NO_PROXY = '127.0.0.1';
env.no_proxy = env.NO_PROXY;

const PYTHON = `${import.meta.dirname}/python/.venv/bin/python`;
/** More than any test needs, and than all of them need, so that a run always ends. */
const TEST_TIMEOUT_MS = 90_000;
const RUN_TIMEOUT_MS = 300_000;

chdir(import.meta.dirname);
const children = [];
const servers = [];
let backend;

async function main() {
  await server.checkRequirements();
  if (!existsSync(PYTHON)) {
    throw new Error('the Python SDKs are not installed: run scripts/test-sdk.sh, which installs them');
  }
  backend = await startBackend(server.HOST_INTERFACE);
  const backendUrl = `http://${server.HOST}:${backend.port}`;

  const configurations = Object.entries({ main: MAIN, strict: STRICT, asking: ASKING });
  const starts = configurations.map(async ([name, configuration]) => {
    const started = await server.startNodes(configuration, backendUrl, Number(env.TEST_NODES ?? 1));
    servers.push(...started);
    return [name, started.map((node) => node.address)];
  });
  env.SDK_TESTS = JSON.stringify({
    nodes: Object.fromEntries(await Promise.all(starts)),
    backendUrl,
    backendPort: backend.port,
    apiKey: API_KEY,
    tokenSecret: TOKEN_SECRET,
  });

  const results = await Promise.all(commands(argv.slice(2)).map((command) => finished(...command)));
  return results.every((code) => code === 0);
}

/** The programs that run the chosen tests, or all of them. */
function commands(chosen) {
  const inFolder = (folder, pattern) => {
    const files = readdirSync(folder).filter((name) => pattern.test(name));
    return files.map((name) => `${folder}/${name}`);
  };
  const files =
    chosen.length > 0 ? chosen : [...inFolder('javascript', /\.test\.js$/), ...inFolder('python', /^test_/)];
  const wrong = files.find((file) => !existsSync(file) || !/\.(js|py)$/.test(file));
  if (wrong) {
    throw new Error(`there is no test file ${wrong}`);
  }
  const javascript = files.filter((file) => file.endsWith('.js'));
  const python = files.filter((file) => file.endsWith('.py'));
  const commands = [];
  if (javascript.length > 0) {
    const options = [`--test-timeout=${TEST_TIMEOUT_MS}`, '--test-force-exit'];
    commands.push([process.execPath, ['--test', ...options, ...javascript]]);
  }
  if (python.length > 0) {
    // The warnings are about the insides of the SDKs.
    const options = ['-W', 'ignore', '-m', 'unittest', '--quiet'];
    commands.push([PYTHON, [...options, ...python.map((file) => basename(file))], { cwd: 'python' }]);
  }
  return commands;
}

/** The exit code of a program, or null when it was killed. */
async function finished(program, args, options) {
  const child = spawn(program, args, { stdio: 'inherit', timeout: RUN_TIMEOUT_MS, ...options });
  children.push(child);
  const [code] = await once(child, 'exit');
  return code;
}

async function cleanUp() {
  children.forEach((child) => child.kill());
  await Promise.all(servers.map((started) => started.stop()));
  await server.removeContainers();
  backend?.stop();
}

for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, async () => {
    await cleanUp();
    exit(1);
  });
}

let isPassed = false;
try {
  isPassed = await main();
} catch (error) {
  console.error(error.message);
}
await cleanUp();
exit(isPassed ? 0 : 1);
