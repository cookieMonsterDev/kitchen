import assert from 'node:assert/strict';

import {
  WIRES,
  apiOf,
  backendUrl,
  channelIn,
  connectedOverLink,
  payload,
  publishAll,
  received,
  subscribed,
} from '../support/clients.js';
import { MAIN } from '../support/configuration.js';
import { startServer } from '../support/server.js';
import { suite, test } from '../support/test.js';

async function cut(link, client) {
  link.cut();
  await client.events.next('connecting');
}

/** What the event `subscribed` says about recovery. */
function recovery({ wasRecovering, recovered, hasRecoveredPublications }) {
  return { wasRecovering, recovered, hasRecoveredPublications };
}

const NOT_ASKED = { wasRecovering: false, recovered: false, hasRecoveredPublications: false };
const NOTHING_MISSED = { wasRecovering: true, recovered: true, hasRecoveredPublications: false };
const ALL_BACK = { wasRecovering: true, recovered: true, hasRecoveredPublications: true };
const LOST = { wasRecovering: true, recovered: false, hasRecoveredPublications: false };

suite('recovery after a cut connection', () => {
  for (const { transport, encoding } of WIRES) {
    test(`missed messages come back in order over ${transport} with ${encoding}`, async (t) => {
      const { link, client } = await connectedOverLink(t, { transport, encoding });
      const subscription = await subscribed(client, channelIn('recovery'));
      assert.deepEqual(recovery(subscription.start), NOT_ASKED);
      assert.equal(subscription.start.recoverable, true);
      const api = apiOf('main');
      await publishAll(api, subscription.channel, [1, 2]);
      await cut(link, client);
      await publishAll(api, subscription.channel, [3, 4, 5]);
      link.repair();
      assert.deepEqual(recovery(await subscription.events.next('subscribed')), ALL_BACK);
      await publishAll(api, subscription.channel, [6]);
      const numbers = [1, 2, 3, 4, 5, 6].map((number) => payload(encoding, number));
      assert.deepEqual(await received(subscription, 6), numbers);
    });
  }

  test('a client that missed nothing is told so', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('recovery'));
    await cut(link, client);
    link.repair();
    assert.deepEqual(recovery(await subscription.events.next('subscribed')), NOTHING_MISSED);
  });

  test('many missed messages come back', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('stream'));
    await cut(link, client);
    const numbers = Array.from({ length: 2000 }, (_, index) => index);
    await publishAll(apiOf('main'), subscription.channel, numbers);
    link.repair();
    assert.deepEqual(recovery(await subscription.events.next('subscribed')), ALL_BACK);
    assert.deepEqual(await received(subscription, 2000), numbers);
  });

  test('messages that come while the client recovers are neither lost nor doubled', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('stream'));
    const api = apiOf('main');
    const numbers = Array.from({ length: 1000 }, (_, index) => index);
    const calls = numbers.map((number) => () => api.publish({ channel: subscription.channel, data: number }));
    for (const [index, publish] of calls.entries()) {
      if (index % 200 === 100) {
        link.cut();
      }
      if (index % 200 === 150) {
        link.repair();
      }
      await publish();
    }
    assert.deepEqual(await received(subscription, 1000), numbers);
    assert.deepEqual(subscription.events.unread('publication'), []);
  });

  test('a client can continue where another one stopped', async (t) => {
    const channel = channelIn('recovery');
    const api = apiOf('main');
    const { offset, epoch } = await api.publish({ channel, data: 1 });
    await publishAll(api, channel, [2, 3]);
    const { client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channel, { since: { offset, epoch } });
    assert.deepEqual(recovery(subscription.start), ALL_BACK);
    assert.deepEqual(await received(subscription, 2), [2, 3]);
  });

  test('a client asks for recovery where the namespace only allows it', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const asks = await subscribed(client, channelIn('recoverable'), { recoverable: true });
    const other = await subscribed(client, channelIn('recoverable'));
    assert.equal(asks.start.recoverable, true);
    assert.equal(other.start.recoverable, false);
    await cut(link, client);
    const api = apiOf('main');
    await publishAll(api, asks.channel, [1]);
    await publishAll(api, other.channel, [1]);
    link.repair();
    assert.deepEqual(recovery(await asks.events.next('subscribed')), ALL_BACK);
    assert.deepEqual(recovery(await other.events.next('subscribed')), NOT_ASKED);
    assert.deepEqual(await received(asks, 1), [1]);
    assert.deepEqual(other.events.unread('publication'), []);
  });

  test('a namespace without recovery only counts', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('positions'));
    const { positioned, recoverable, streamPosition } = subscription.start;
    assert.deepEqual({ positioned, recoverable }, { positioned: true, recoverable: false });
    assert.equal(streamPosition.offset, 0);
    await cut(link, client);
    await publishAll(apiOf('main'), subscription.channel, [1]);
    link.repair();
    const again = await subscription.events.next('subscribed');
    assert.deepEqual(recovery(again), NOT_ASKED);
    assert.equal(again.streamPosition.offset, 1);
  });
});

suite('recovery that is impossible', () => {
  test('the history is shorter than what the client missed', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('recovery'));
    await cut(link, client);
    // The namespace keeps 10.
    const numbers = Array.from({ length: 11 }, (_, index) => index);
    await publishAll(apiOf('main'), subscription.channel, numbers);
    link.repair();
    const again = await subscription.events.next('subscribed');
    assert.deepEqual(recovery(again), LOST);
    await publishAll(apiOf('main'), subscription.channel, ['next']);
    assert.deepEqual(await received(subscription, 1), ['next']);
  });

  test('exactly the size of the history still comes back', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('recovery'));
    await cut(link, client);
    const numbers = Array.from({ length: 10 }, (_, index) => index);
    await publishAll(apiOf('main'), subscription.channel, numbers);
    link.repair();
    assert.deepEqual(recovery(await subscription.events.next('subscribed')), ALL_BACK);
    assert.deepEqual(await received(subscription, 10), numbers);
  });

  test('the client missed more than the namespace sends at once', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('capped'));
    await cut(link, client);
    // The limit is 3.
    await publishAll(apiOf('main'), subscription.channel, [1, 2, 3, 4]);
    link.repair();
    const again = await subscription.events.next('subscribed');
    assert.deepEqual(recovery(again), LOST);
    await publishAll(apiOf('main'), subscription.channel, ['next']);
    assert.deepEqual(await received(subscription, 1), ['next']);
  });

  test('the history was removed', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('recovery'));
    await cut(link, client);
    const api = apiOf('main');
    await publishAll(api, subscription.channel, [1]);
    await api.historyRemove({ channel: subscription.channel });
    link.repair();
    assert.deepEqual(recovery(await subscription.events.next('subscribed')), LOST);
  });

  test('a message that is not in the history cannot come back', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const subscription = await subscribed(client, channelIn('recovery'));
    const api = apiOf('main');
    await cut(link, client);
    await api.publish({ channel: subscription.channel, data: 1, skipHistory: true });
    await publishAll(api, subscription.channel, [2]);
    link.repair();
    // It has no offset, so that not even the server knows that something is missing.
    assert.deepEqual(recovery(await subscription.events.next('subscribed')), ALL_BACK);
    assert.deepEqual(await received(subscription, 1), [2]);
  });

  test('the server restarted and has lost the history', async (t) => {
    const servers = [await startServer(MAIN, backendUrl)];
    t.after(() => Promise.all(servers.map((server) => server.stop())));
    const { link, client } = await connectedOverLink(t, { address: servers[0].address });
    const subscription = await subscribed(client, channelIn('recovery'));
    await publishAll(apiOf('main', servers[0].address), subscription.channel, [1, 2]);
    await received(subscription, 2);

    servers.push(await startServer(MAIN, backendUrl));
    link.repair(servers[1].address);
    await servers.shift().stop();
    assert.equal(await client.events.nextCode('connecting'), '3001 shutdown');
    const again = await subscription.events.next('subscribed');
    assert.deepEqual(recovery(again), LOST);
    await publishAll(apiOf('main', servers[0].address), subscription.channel, [3]);
    assert.deepEqual(await received(subscription, 1), [3]);
  });
});
