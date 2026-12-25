import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:http';

import { connectedAs, subscribed, uniqueName } from '../support/clients.js';
import { Latest } from '../support/events.js';
import { exampleOf } from '../support/examples.js';
import { HOST, HOST_INTERFACE, startServer } from '../support/server.js';
import { ownSuite, test } from '../support/test.js';

const PAGE = 'guides/webhooks.md';

function newSecret() {
  return `whsec_${randomBytes(32).toString('base64')}`;
}

/** Listens until the test ends, and answers like a function that takes a `Request`. */
async function listen(t, respond) {
  const http = createServer(async (incoming, outgoing) => {
    const { method, headers } = incoming;
    const body = Buffer.concat(await Array.fromAsync(incoming));
    const response = await respond(new Request('http://backend', { method, headers, body }));
    outgoing.writeHead(response.status).end();
  });
  http.listen(0, HOST_INTERFACE);
  await once(http, 'listening');
  t.after(() => http.close());
  return `http://${HOST}:${http.address().port}`;
}

ownSuite('webhooks', () => {
  test('the function of the documentation learns who and what is there', async (t) => {
    const takeEvents = await exampleOf(PAGE, 'takeEvents');
    const [oldSecret, secret] = [newSecret(), newSecret()];
    const now = {};
    const [states, answers] = [new Latest('what is there'), new Latest('answers')];
    const url = await listen(t, async (request) => {
      const forged = await takeEvents(request.clone(), newSecret(), () => {});
      const response = await takeEvents(request, oldSecret, (type, timestamp, data) => {
        const [subject, state] = type.split('.');
        now[subject] = [state, data.channel ?? data.id, timestamp <= new Date()];
      });
      answers.set([forged.status, response.status]);
      states.set({ ...now });
      return response;
    });
    const server = await startServer({
      namespaces: { default: { subscribe: 'users', webhooks: true, empty_delay: '100ms' } },
      statuses: ['ready'],
      webhooks: { url, secrets: [secret, oldSecret] },
    });
    t.after(() => server.stop());

    const user = uniqueName('robot');
    const robot = await connectedAs(t, user, { address: server.address });
    const { channel } = await subscribed(robot, uniqueName('news'));
    await states.until({ channel: ['occupied', channel, true], user: ['online', user, true] });
    robot.disconnect();
    await states.until({ channel: ['empty', channel, true], user: ['offline', user, true] });
    await answers.until([400, 204]);
  });
});
