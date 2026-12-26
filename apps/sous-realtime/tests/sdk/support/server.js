import { execFile, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { existsSync } from 'node:fs';
import { createServer } from 'node:net';
import process, { platform } from 'node:process';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

import { forCentrifugo, forSousRealtime } from './configuration.js';

const CENTRIFUGO_IMAGE =
  'centrifugo/centrifugo:v6.10.6@sha256:dd6be8f36884d40c4e71196881b53afd0c10022133facb0d81acff585c4bc0fc';
const BINARY = fileURLToPath(new URL('../../../../../target/debug/sous-realtime', import.meta.url));

/** Names this run of the tests on its containers. scripts/test-e2e.sh chooses it to find them, too. */
export const RUN = process.env.TEST_RUN ?? String(process.pid);
const LABEL = `sous-realtime-test-run=${RUN}`;

const START_TIMEOUT_MS = 20_000;
const STOP_TIMEOUT_MS = 40_000;

const run = promisify(execFile);

const children = new Set();
// Without this a server would go on when its run or its test ends early.
process.once('exit', () => children.forEach((child) => child.kill('SIGKILL')));

/** Which server is tested: `centrifugo` or `sous-realtime`. */
const SERVER = process.env.SERVER || 'sous-realtime';
const image = SERVER === 'centrifugo' ? CENTRIFUGO_IMAGE : process.env.TEST_IMAGE;

/** The host as the server under test sees it. */
export const HOST = image ? 'host.docker.internal' : '127.0.0.1';
/** Where a program on this host must listen for it. Docker Desktop also reaches the loopback address. */
export const HOST_INTERFACE = image && platform === 'linux' ? '0.0.0.0' : '127.0.0.1';

/** Fails with an explanation when the server cannot be started here. */
export async function checkRequirements() {
  if (!['centrifugo', 'sous-realtime'].includes(SERVER)) {
    throw new Error(`SERVER is centrifugo or sous-realtime, not ${SERVER}`);
  }
  if (image) {
    await run('docker', ['image', 'inspect', image]).catch(async () => {
      if (SERVER !== 'centrifugo') {
        throw new Error(`there is no image ${image}`);
      }
      await run('docker', ['pull', image]);
    });
  } else if (!existsSync(BINARY)) {
    throw new Error('the server is not built: run cargo build -p sous-realtime, or set TEST_IMAGE');
  }
}

/** Starts as many nodes as `TEST_NODES` says, which share everything, and waits until they are ready. */
export async function startNodes(configuration, backendUrl) {
  const count = Number(process.env.TEST_NODES ?? 1);
  const url = SERVER === 'sous-realtime' ? process.env.TEST_REDIS_URL : undefined;
  if (count > 1 && !url) {
    throw new Error('several nodes need TEST_REDIS_URL');
  }
  // So that servers with other configurations do not meet.
  const redis = url && { REDIS_URL: url, REDIS_PREFIX: `sdk-tests-${randomUUID()}` };
  return Promise.all(Array.from({ length: count }, () => start(configuration, backendUrl, redis)));
}

/** Starts one node and waits until it is ready. It shares nothing with others, even if it has a Redis. */
export async function startServer(configuration, backendUrl, redisUrl) {
  const redis = redisUrl && { REDIS_URL: redisUrl, REDIS_PREFIX: `sdk-tests-${randomUUID()}` };
  return start(configuration, backendUrl, redis);
}

async function start(configuration, backendUrl, redis) {
  const port = await freePort();
  const command = commandFor(configuration, backendUrl, port, redis);
  const child = spawn(command.program, command.args, { env: command.env, stdio: ['ignore', 'pipe', 'pipe'] });
  children.add(child);
  const server = new Server(child, `127.0.0.1:${port}`, containerName(port));
  try {
    await server.waitUntilReady();
  } catch (error) {
    await server.kill();
    throw error;
  }
  return server;
}

/** Removes what a test process that ended early has left behind. */
export async function removeContainers() {
  if (!image) {
    return;
  }
  const { stdout } = await run('docker', ['ps', '--all', '--quiet', '--filter', `label=${LABEL}`]);
  const containers = stdout.split('\n').filter(Boolean);
  if (containers.length > 0) {
    await run('docker', ['rm', '--force', ...containers]);
  }
}

class Server {
  #child;
  #container;
  #output = '';
  #ended;

  constructor(child, address, container) {
    this.#child = child;
    this.#container = container;
    this.address = address;
    for (const stream of [child.stdout, child.stderr]) {
      stream.setEncoding('utf8').on('data', (text) => (this.#output += text));
    }
    this.#ended = new Promise((resolve) => {
      child.once('error', (error) => resolve(error.message));
      child.once('close', (code, signal) => resolve(`exit code ${code}, signal ${signal}`));
    });
  }

  async waitUntilReady() {
    const path = SERVER === 'centrifugo' ? '/health' : '/health/ready';
    const deadline = Date.now() + START_TIMEOUT_MS;
    let end;
    this.#ended.then((reason) => (end = reason));
    while (Date.now() < deadline && !end) {
      const response = await fetch(`http://${this.address}${path}`).catch(() => undefined);
      if (response?.ok) {
        return;
      }
      await sleep(20);
    }
    throw new Error(`the server did not become ready (${end ?? 'timeout'}):\n${this.#output}`);
  }

  /** Asks the server to end, as an administrator would, and waits for it. */
  async stop() {
    // An attached `docker run` forwards the signal.
    this.#child.kill('SIGTERM');
    const timeout = sleep(STOP_TIMEOUT_MS, 'timeout', { ref: false });
    if ((await Promise.race([this.#ended, timeout])) === 'timeout') {
      await this.kill();
      throw new Error(`the server ignored SIGTERM:\n${this.#output}`);
    }
  }

  async kill() {
    this.#child.kill('SIGKILL');
    await this.#ended;
    if (image) {
      // It goes on without its `docker run`, unless it has never started.
      await run('docker', ['rm', '--force', this.#container]);
    }
  }
}

function commandFor(configuration, backendUrl, port, redis) {
  const variables = {};
  const settings = { ...forSousRealtime(configuration, backendUrl), ...redis };
  for (const [name, value] of Object.entries(settings)) {
    if (value !== undefined) {
      variables[`SOUS_REALTIME_${name}`] = String(value);
    }
  }
  if (!image) {
    return { program: BINARY, args: [], env: { ...variables, SOUS_REALTIME_LISTEN_ADDR: `127.0.0.1:${port}` } };
  }

  const isCentrifugo = SERVER === 'centrifugo';
  const shared = [
    ...['run', '--rm', '--name', containerName(port), '--label', LABEL],
    ...['--publish', `127.0.0.1:${port}:${isCentrifugo ? 8000 : 8080}`],
    ...['--add-host', 'host.docker.internal:host-gateway'],
  ];
  if (isCentrifugo) {
    const start = 'printenv CONFIGURATION > /tmp/config.json && exec centrifugo --config /tmp/config.json';
    return {
      program: 'docker',
      args: [...shared, '--env', 'CONFIGURATION', '--entrypoint', 'sh', image, '-c', start],
      env: { ...process.env, CONFIGURATION: JSON.stringify(forCentrifugo(configuration, backendUrl)) },
    };
  }
  const names = Object.keys(variables).flatMap((name) => ['--env', name]);
  return { program: 'docker', args: [...shared, ...names, image], env: { ...process.env, ...variables } };
}

function containerName(port) {
  return `sous-realtime-sdk-${RUN}-${port}`;
}

/** A port below those that the system gives to outgoing connections, so that none takes it meanwhile. */
async function freePort() {
  while (true) {
    const port = 10_000 + Math.floor(Math.random() * 20_000);
    const probe = createServer();
    const isFree = await new Promise((resolve) => {
      probe.once('error', () => resolve(false));
      probe.listen(port, '127.0.0.1', () => resolve(true));
    });
    if (isFree) {
      await new Promise((resolve) => probe.close(resolve));
      return port;
    }
  }
}
