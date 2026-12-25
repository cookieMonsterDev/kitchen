import process from 'node:process';
import { suite as nodeSuite } from 'node:test';

export { test } from 'node:test';

// Lets a test process that is stopped end its own servers, see `support/server.js`.
process.once('SIGTERM', () => process.exit(1));

/** Tests that run side by side. */
export function suite(name, define) {
  nodeSuite(name, { concurrency: true }, define);
}
