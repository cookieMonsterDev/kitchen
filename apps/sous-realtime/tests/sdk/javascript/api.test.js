import assert from 'node:assert/strict';

import { apiOf, channelIn, connected, connectedAs, received, requestApi, subscribed, uniqueName } from '../support/clients.js';
import { API_KEY } from '../support/configuration.js';
import { suite, test } from '../support/test.js';
import { secondsFromNow } from '../support/time.js';

// `python/test_api.py` calls every method and checks its result. These tests are about what the calls
// do to clients, and about requests that no SDK would send.

const ERRORS = {
  badRequest: { error: { code: 107, message: 'bad request' } },
  unknownChannel: { error: { code: 102, message: 'unknown channel' } },
  notAvailable: { error: { code: 108, message: 'not available' } },
  notFound: { error: { code: 104, message: 'not found' } },
};
const DONE = { result: {} };

async function statusOf(method, options) {
  const response = await requestApi('main', method, options);
  return response.status;
}

/** The answer to a request that is made by hand. */
async function answerTo(method, request) {
  const response = await requestApi('main', method, { body: JSON.stringify(request) });
  assert.equal(response.status, 200);
  return response.json();
}

suite('requests to the server API', () => {
  test('need the key', async () => {
    assert.equal(await statusOf('info', { headers: {} }), 401);
    assert.equal(await statusOf('info', { headers: { 'X-API-Key': 'wrong' } }), 401);
    assert.equal(await statusOf('info', { headers: { Authorization: 'apikey wrong' } }), 401);
    assert.equal(await statusOf('info', { headers: { Authorization: `apikey ${API_KEY}` } }), 200);
    assert.equal(await statusOf('info', { headers: { 'X-API-Key': API_KEY } }), 200);
  });

  test('come with POST to a method that exists', async () => {
    assert.equal(await statusOf('info', { method: 'GET' }), 405);
    assert.equal(await statusOf('no_such_method'), 404);
  });

  test('must be JSON with the right types', async () => {
    assert.equal(await statusOf('publish', { body: '{"channel": ' }), 400);
    assert.equal(await statusOf('publish', { body: '{"channel": 1, "data": 1}' }), 400);
    assert.equal(await statusOf('info', { body: '' }), 400);
  });

  for (const [what, method, request, expected] of [
    ['publish without a channel', 'publish', { data: 1 }, ERRORS.badRequest],
    ['publish without data', 'publish', { channel: 'a' }, ERRORS.badRequest],
    ['publish null', 'publish', { channel: 'a', data: null }, DONE],
    ['publish with an unknown field', 'publish', { channel: 'a', data: 1, salt: 2 }, DONE],
    ['publish to a wrong namespace', 'publish', { channel: 'nowhere:a', data: 1 }, ERRORS.unknownChannel],
    ['broadcast without channels', 'broadcast', { data: 1 }, ERRORS.badRequest],
    ['subscribe without a channel', 'subscribe', { user: 'nobody' }, ERRORS.badRequest],
    ['subscribe to a wrong namespace', 'subscribe', { user: 'nobody', channel: 'nowhere:a' }, ERRORS.unknownChannel],
    ['subscribe nobody', 'subscribe', { user: 'nobody', channel: 'a' }, DONE],
    ['unsubscribe from a wrong namespace', 'unsubscribe', { user: 'a', channel: 'nowhere:a' }, ERRORS.unknownChannel],
    ['disconnect nobody', 'disconnect', { user: 'nobody' }, DONE],
    ['refresh nobody', 'refresh', { user: 'nobody' }, DONE],
    ['history where none is kept', 'history', { channel: 'users:a' }, ERRORS.notAvailable],
    ['remove a history where none is kept', 'history_remove', { channel: 'users:a' }, ERRORS.notAvailable],
    ['presence where none is kept', 'presence', { channel: 'users:a' }, ERRORS.notAvailable],
    ['presence stats where none are kept', 'presence_stats', { channel: 'users:a' }, ERRORS.notAvailable],
  ]) {
    test(`the answer to: ${what}`, async () => {
      assert.deepEqual(await answerTo(method, request), expected);
    });
  }

  test('a broadcast says what happened in each channel', async () => {
    const answer = await answerTo('broadcast', { channels: ['a', 'nowhere:a'], data: 1 });
    assert.deepEqual(answer, { result: { responses: [DONE, ERRORS.unknownChannel] } });
  });

  test('a batch says what happened to each command', async () => {
    const publish = (channel) => ({ publish: { channel, data: 1 } });
    const commands = [publish('a'), publish('nowhere:a'), {}, { no_such_method: {} }, publish('a')];
    const replies = [{ publish: {} }, ERRORS.unknownChannel, ERRORS.notFound, ERRORS.notFound, { publish: {} }];
    assert.deepEqual(await answerTo('batch', { commands }), { replies });
  });
});

suite('the server API disconnects clients', () => {
  test('all of a user, and nobody else', async (t) => {
    const user = uniqueName('user');
    const [one, two, other] = await Promise.all([connectedAs(t, user), connectedAs(t, user), connectedAs(t, 'other')]);
    await apiOf('main').disconnect({ user });
    assert.equal(await one.events.nextCode('disconnected'), '3503 force disconnect');
    assert.equal(await two.events.nextCode('disconnected'), '3503 force disconnect');
    await other.rpc('fence', {});
    assert.equal(other.state, 'connected');
  });

  test('with a code that lets them come back', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user);
    await client.events.next('connecting');
    await apiOf('main').disconnect({ user, disconnect: { code: 4000, reason: 'moving' } });
    assert.equal(await client.events.nextCode('connecting'), '4000 moving');
    await client.events.next('connected');
  });

  test('with a code that keeps them away', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user);
    await apiOf('main').disconnect({ user, disconnect: { code: 4999, reason: 'closed' } });
    assert.equal(await client.events.nextCode('disconnected'), '4999 closed');
  });

  test('one connection, or all but some', async (t) => {
    const user = uniqueName('user');
    const [one, two, three] = await Promise.all([1, 2, 3].map(() => connectedAs(t, user)));
    const api = apiOf('main');
    await api.disconnect({ user, client: one.id });
    await one.events.next('disconnected');
    await api.disconnect({ user, whitelist: [two.id] });
    await three.events.next('disconnected');
    await two.rpc('fence', {});
    assert.equal(two.state, 'connected');
  });

  test('anonymous clients too, one by one', async (t) => {
    const [one, other] = await Promise.all([connected(t), connected(t)]);
    await apiOf('main').disconnect({ user: '', client: one.id });
    assert.equal(await one.events.nextCode('disconnected'), '3503 force disconnect');
    await other.rpc('fence', {});
    assert.equal(other.state, 'connected');
  });
});

suite('the server API publishes', () => {
  test('to many channels at once', async (t) => {
    const client = await connected(t);
    const subscriptions = await Promise.all([1, 2, 3].map(() => subscribed(client, channelIn())));
    const channels = subscriptions.map(({ channel }) => channel);
    await apiOf('main').broadcast({ channels, data: 'hello', tags: { kind: 'news' } });
    for (const { channel, events } of subscriptions) {
      assert.deepEqual(await events.next('publication'), { channel, data: 'hello', tags: { kind: 'news' } });
    }
  });

  test('a message once, however often it is told to', async (t) => {
    const client = await connectedAs(t, 'user');
    const [plain, withHistory] = await Promise.all([
      subscribed(client, channelIn('users')),
      subscribed(client, channelIn('history')),
    ]);
    const api = apiOf('main');
    for (const { channel, events } of [plain, withHistory]) {
      const first = await api.publish({ channel, data: 1, idempotencyKey: 'key' });
      const second = await api.publish({ channel, data: 2, idempotencyKey: 'key' });
      assert.deepEqual(second, first);
      await api.publish({ channel, data: 3, idempotencyKey: 'other key' });
      assert.deepEqual(await received({ events }, 2), [1, 3]);
    }
  });

  test('a message without the history', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('history'));
    const { channel } = subscription;
    await apiOf('main').publish({ channel, data: 1, skipHistory: true });
    assert.deepEqual(await subscription.events.next('publication'), { channel, data: 1 });
    assert.deepEqual((await subscription.history({ limit: 1 })).publications, []);
  });

  test('only newer versions of a document', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('history'));
    const api = apiOf('main');
    for (const version of [2, 1, 2, 3]) {
      await api.publish({ channel: subscription.channel, data: version, version });
    }
    await api.publish({ channel: subscription.channel, data: 'new epoch', version: 1, versionEpoch: 'b' });
    assert.deepEqual(await received(subscription, 3), [2, 3, 'new epoch']);
  });
});

suite('the server API refreshes connections', () => {
  test('and ends them at the new time', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user);
    await client.events.next('connecting');
    await apiOf('main').refresh({ user, expireAt: secondsFromNow(1) });
    // The SDK does not get to know the time, so that the server gives it about 25 seconds more.
    assert.equal(await client.events.nextCode('connecting', { milliseconds: 40_000 }), '3005 connection expired');
  });

  test('with new information about the user', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user, { claims: { info: { visit: 1 } } });
    await apiOf('main').refresh({ user, expireAt: secondsFromNow(60), info: { visit: 2 } });
    const subscription = await subscribed(client, channelIn('users'));
    await subscription.publish('hello');
    assert.deepEqual((await subscription.events.next('publication')).info.connInfo, { visit: 2 });
  });
});
