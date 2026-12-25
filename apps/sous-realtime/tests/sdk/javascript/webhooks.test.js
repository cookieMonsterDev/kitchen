import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:http';

import { connectedAs, subscribed, uniqueName } from '../support/clients.js';
import { Latest } from '../support/events.js';
import { exampleOf } from '../support/examples.js';
import { HOST, HOST_INTERFACE, startNodes } from '../support/server.js';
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

/** Starts nodes that send their events there until the test ends. */
async function startNodesFor(t, webhooks) {
  const nodes = await startNodes({
    namespaces: { default: { subscribe: 'users', webhooks: true, empty_delay: '100ms' } },
    statuses: ['ready'],
    webhooks,
  });
  t.after(() => Promise.all(nodes.map((node) => node.stop())));
  return nodes;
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
    const [{ address }] = await startNodesFor(t, { url, secrets: [secret, oldSecret] });

    const user = uniqueName('robot');
    const robot = await connectedAs(t, user, { address });
    const { channel } = await subscribed(robot, uniqueName('news'));
    await states.until({ channel: ['occupied', channel, true], user: ['online', user, true] });
    robot.disconnect();
    await states.until({ channel: ['empty', channel, true], user: ['offline', user, true] });
    await answers.until([400, 204]);
  });

  test('each event comes once, also when the last one leaves another node than the first', async (t) => {
    const takeEvents = await exampleOf(PAGE, 'takeEvents');
    const secret = newSecret();
    const types = {};
    const told = new Latest('the events so far');
    const url = await listen(t, (request) =>
      takeEvents(request, secret, (type, _, data) => {
        (types[data.channel ?? data.id] ??= []).push(type);
        told.set(structuredClone(types));
      }),
    );
    const nodes = await startNodesFor(t, { url, secrets: [secret] });
    const join = async (user, channel, { address }) => {
      const client = await connectedAs(t, user, { address });
      await subscribed(client, channel);
      return client;
    };

    const [robot, other, news, prices] = ['robot', 'other', 'news', 'prices'].map((prefix) => uniqueName(prefix));
    const first = await join(robot, news, nodes[0]);
    const last = await join(robot, news, nodes.at(-1));
    const neighbor = await join(other, prices, nodes[0]);
    const [online, occupied] = [['user.online'], ['channel.occupied']];
    await told.until({ [robot]: online, [news]: occupied, [other]: online, [prices]: occupied });

    first.disconnect();
    neighbor.disconnect();
    const [offline, empty] = [[...online, 'user.offline'], [...occupied, 'channel.empty']];
    await told.until({ [robot]: online, [news]: occupied, [other]: offline, [prices]: empty });
    last.disconnect();
    const everything = { [robot]: offline, [news]: empty, [other]: offline, [prices]: empty };
    await told.until(everything);
    // Nodes that stop first finish what they were sending.
    await Promise.all(nodes.map((node) => node.stop()));
    await told.until(everything);
  });
});
