import process, { env } from 'node:process';
import { suite as nodeSuite } from 'node:test';

export { test } from 'node:test';

// Lets a test process that is stopped end its own servers, see `support/server.js`.
process.once('SIGTERM', () => process.exit(1));

/** Tests that run side by side. */
export function suite(name, define) {
  nodeSuite(name, { concurrency: true }, define);
}

/** Tests of something that only sous-realtime has. */
export function ownSuite(name, define) {
  const skip = env.SERVER === 'centrifugo' && 'Centrifugo does not have this';
  nodeSuite(name, { concurrency: true, skip }, define);
}
