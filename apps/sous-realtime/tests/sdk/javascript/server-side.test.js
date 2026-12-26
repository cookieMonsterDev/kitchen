import assert from 'node:assert/strict';
import { env } from 'node:process';

import {
  WIRES,
  apiOf,
  backendUrl,
  channelIn,
  connected,
  connectedAs,
  connectedOverLink,
  connectionToken,
  payload,
  publishAll,
  received,
  refused,
  refusedConnection,
  refusedSubscription,
  subscribed,
  uniqueName,
} from '../support/clients.js';
import { MAIN } from '../support/configuration.js';
import { Link } from '../support/link.js';
import { startServer } from '../support/server.js';
import { suite, test } from '../support/test.js';

const isWithRedis = env.SERVER !== 'centrifugo' && !env.TEST_IMAGE && Boolean(env.TEST_REDIS_URL);
const WITH_REDIS = { skip: !isWithRedis && 'it cuts target/debug/sous-realtime off from TEST_REDIS_URL' };

// Every user with a name gets the channel `personal:#<user>` by itself. The events of server-side
// subscriptions come from the client.

suite('server-side subscriptions', () => {
  test('a user gets the messages of the personal channel', async (t) => {
    const user = uniqueName('user');
    const [client, other] = await Promise.all([connectedAs(t, user), connectedAs(t, user)]);
    const channel = `personal:#${user}`;
    const { recoverable, positioned } = await client.events.next('subscribed', { channel: channel });
    assert.deepEqual({ recoverable, positioned }, { recoverable: true, positioned: true });
    await apiOf('main').publish({ channel, data: 'for you' });
    for (const each of [client, other]) {
      const publication = await each.events.next('publication');
      assert.deepEqual(publication, { channel, data: 'for you', offset: 1 });
    }
  });

  test('an anonymous client has no personal channel', async (t) => {
    const client = await connected(t);
    const channel = channelIn();
    await apiOf('main').subscribe({ user: '', client: client.id, channel });
    // Nothing came before the channel that the test asked for.
    assert.equal((await client.events.next('subscribed')).channel, channel);
  });

  test('a client cannot subscribe to its personal channel once more', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user);
    assert.equal(await refusedSubscription(client, `personal:#${user}`), '105 already subscribed');
  });

  test('the token names channels', async (t) => {
    const channels = [channelIn('closed'), channelIn('closed')];
    const client = await connectedAs(t, uniqueName('user'), { claims: { channels } });
    const api = apiOf('main');
    for (const channel of channels) {
      await client.events.next('subscribed', { channel: channel });
      await api.publish({ channel, data: channel });
      assert.deepEqual(await client.events.next('publication'), { channel, data: channel, offset: 1 });
    }
  });

  for (const { transport, encoding } of WIRES) {
    test(`a channel about which there is nothing to say arrives over ${transport} with ${encoding}`, async (t) => {
      const channel = channelIn('users');
      const claims = { channels: [channel] };
      const client = await connectedAs(t, uniqueName('user'), { transport, encoding, claims });
      await client.events.next('subscribed', { channel: channel });
      await apiOf('main').publish({ channel, data: 'hello' });
      assert.deepEqual(await received(client, 1), [payload(encoding, 'hello')]);
    });
  }

  test('the token says more about each channel', async (t) => {
    const channel = channelIn('closed');
    const subs = {
      [channel]: { info: { role: 'cook' }, data: { topic: 'soup' }, override: { force_recovery: { value: true } } },
    };
    const client = await connectedAs(t, uniqueName('user'), { claims: { subs } });
    const { data, recoverable } = await client.events.next('subscribed', { channel: channel });
    assert.deepEqual({ data, recoverable }, { data: { topic: 'soup' }, recoverable: true });
    const { presence } = await apiOf('main').presence({ channel });
    assert.deepEqual(presence[client.id].chanInfo, { role: 'cook' });
  });

  test('the backend names channels', async (t) => {
    const [plain, detailed] = [channelIn('closed'), channelIn('closed')];
    const result = { user: 'user', channels: [plain], subs: { [detailed]: { data: { topic: 'soup' } } } };
    const client = await connected(t, 'asking', { data: { backend: { answer: { result } } } });
    const events = await client.events.take('subscribed', 2);
    const data = Object.fromEntries(events.map((event) => [event.channel, event.data]));
    assert.deepEqual(data, { [plain]: undefined, [detailed]: { topic: 'soup' } });
    await apiOf('asking').publish({ channel: plain, data: 'hello' });
    assert.equal((await client.events.next('publication')).data, 'hello');
  });

  test('a token with a channel that does not exist is refused', async (t) => {
    const token = connectionToken('user', { channels: [channelIn('nowhere')] });
    assert.equal(await refusedConnection(t, 'main', { token }), '102 unknown channel');
  });

  test('an API call subscribes the clients of a user, and unsubscribes them', async (t) => {
    const user = uniqueName('user');
    const clients = await Promise.all([connectedAs(t, user), connectedAs(t, user)]);
    const channel = channelIn('closed');
    const api = apiOf('main');
    await api.subscribe({ user, channel, info: { role: 'cook' }, data: { topic: 'soup' } });
    for (const client of clients) {
      const { data } = await client.events.next('subscribed', { channel: channel });
      assert.deepEqual(data, { topic: 'soup' });
    }
    assert.equal((await api.presenceStats({ channel })).numClients, 2);
    await api.publish({ channel, data: 'one' });
    await api.unsubscribe({ user, channel });
    await api.publish({ channel, data: 'two' });
    for (const client of clients) {
      await client.events.next('unsubscribed', { channel: channel });
      assert.equal((await client.events.next('publication')).data, 'one');
      assert.deepEqual(client.events.unread('publication'), []);
    }
    assert.equal((await api.presenceStats({ channel })).numClients, 0);
  });

  test('an API call can mean one client', async (t) => {
    const user = uniqueName('user');
    const [one, other] = await Promise.all([connectedAs(t, user), connectedAs(t, user)]);
    const channel = channelIn('closed');
    const api = apiOf('main');
    await api.subscribe({ user, client: one.id, channel });
    await one.events.next('subscribed', { channel: channel });
    assert.deepEqual(Object.keys((await api.presence({ channel })).presence), [one.id]);
    assert.equal(
      other.events.unread('subscribed').some((event) => event.channel === channel),
      false,
    );
  });

  test('an API call ends a subscription that the client made', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user);
    const subscription = await subscribed(client, channelIn('users'));
    await apiOf('main').unsubscribe({ user, channel: subscription.channel });
    assert.equal(await subscription.events.nextCode('unsubscribed'), '2000 server unsubscribe');
  });

  test('missed messages come back after a cut connection', async (t) => {
    const channel = channelIn('recovery');
    const { link, client } = await connectedOverLink(t, { claims: { channels: [channel] } });
    await client.events.next('subscribed', { channel: channel });
    link.cut();
    await client.events.next('connecting');
    await publishAll(apiOf('main'), channel, [1, 2, 3]);
    link.repair();
    const { wasRecovering, recovered } = await client.events.next('subscribed', { channel: channel });
    assert.deepEqual({ wasRecovering, recovered }, { wasRecovering: true, recovered: true });
    assert.deepEqual(await received(client, 3), [1, 2, 3]);
  });

  test('a client stays and learns that it has missed something', WITH_REDIS, async (t) => {
    const redis = new URL(env.TEST_REDIS_URL);
    const link = await Link.to(`${redis.hostname}:${redis.port || 6379}`, t);
    redis.host = link.address;
    const server = await startServer(MAIN, backendUrl, redis.href);
    t.after(() => server.stop());
    const [recoverable, plain] = [channelIn('recovery'), channelIn('users')];
    const claims = { channels: [recoverable, plain] };
    const client = await connectedAs(t, uniqueName('user'), { address: server.address, claims });
    await client.events.next('connecting');
    await client.events.next('subscribed', { channel: plain });

    link.cut();
    link.repair();
    assert.deepEqual(await client.events.next('unsubscribed'), { channel: plain });
    await client.events.next('subscribed', { channel: plain });
    for (const channel of [recoverable, plain]) {
      await apiOf('main', server.address).publish({ channel, data: channel });
      assert.equal((await client.events.next('publication')).data, channel);
    }
    // The history of the other channel has everything, so there is nothing to say about it.
    assert.deepEqual(client.events.unread('unsubscribed'), []);
    assert.deepEqual(client.events.unread('connecting'), []);
  });

  test('a subscription of the server API ends with the connection', async (t) => {
    const { link, client } = await connectedOverLink(t);
    const channel = channelIn('closed');
    await apiOf('main').subscribe({ user: 'user', client: client.id, channel });
    await client.events.next('subscribed', { channel: channel });
    link.cut();
    await client.events.next('connecting');
    link.repair();
    await client.events.next('unsubscribed', { channel: channel });
  });

  test('a client can use its server-side channels like others', async (t) => {
    const channel = channelIn('members');
    const client = await connectedAs(t, uniqueName('user'), { claims: { channels: [channel] } });
    await client.events.next('subscribed', { channel: channel });
    await client.publish(channel, 'hello');
    assert.equal((await client.events.next('publication')).data, 'hello');
    assert.equal((await client.history(channel, { limit: 1 })).publications.length, 1);
    assert.deepEqual(Object.keys((await client.presence(channel)).clients), [client.id]);
    assert.equal(await refused(client.publish(channelIn('members'), 'hello')), '103 permission denied');
  });

  test('a client sees who comes and goes in its server-side channels', async (t) => {
    const channel = channelIn('presence');
    const [client, visitor] = await Promise.all([
      connectedAs(t, uniqueName('user'), { claims: { channels: [channel] } }),
      connectedAs(t, 'visitor'),
    ]);
    await client.events.next('subscribed', { channel: channel });
    const subscription = await subscribed(visitor, channel);
    const joins = await client.events.take('join', 2);
    assert.deepEqual(new Set(joins.map(({ info }) => info.client)), new Set([client.id, visitor.id]));
    subscription.unsubscribe();
    assert.equal((await client.events.next('leave')).info.client, visitor.id);
  });
});
