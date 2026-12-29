import assert from 'node:assert/strict';
import { setTimeout as sleep } from 'node:timers/promises';

import {
  WIRES,
  addressOf,
  askedBackend,
  connected,
  connectedAs,
  connectionToken,
  payload,
  refused,
  requestApi,
  subscribed,
  subscriptionToken,
  uniqueName,
} from '../support/clients.js';
import { Events, Latest } from '../support/events.js';
import { exampleOf } from '../support/examples.js';
import { Link } from '../support/link.js';
import { ownSuite, test } from '../support/test.js';
import { PATIENCE_MS } from '../support/time.js';

const PAGE = 'guides/status.md';

/** The statuses without their times. */
function names(statuses) {
  return Object.fromEntries([...statuses].map(([id, { status }]) => [id, status]));
}

ownSuite('status', () => {
  for (const { transport, encoding } of WIRES) {
    test(`a client watches somebody over ${transport} with ${encoding}`, async (t) => {
      const user = uniqueName('robot');
      const watcher = await connected(t, 'main', { transport, encoding });
      const options = { data: payload(encoding, { ids: [user] }) };
      const subscription = await subscribed(watcher, 'status', options);
      assert.deepEqual(subscription.start.data, payload(encoding, { [user]: { status: 'offline' } }));
      const robot = await connectedAs(t, user, { transport, encoding });
      const ready = payload(encoding, { [user]: { status: 'ready' } });
      assert.deepEqual((await subscription.events.next('publication')).data, ready);
      const answer = await robot.rpc('status:set', payload(encoding, { status: 'busy' }));
      assert.deepEqual(answer.data, payload(encoding, {}));
      const { data } = await subscription.events.next('publication');
      const text = encoding === 'protobuf' ? new TextDecoder().decode(data) : JSON.stringify(data);
      assert.match(text, /^\{"robot-[\d-]+":\{"status":"busy","last_active":\d{10}\}\}$/);
    });
  }

  test('the function of the documentation shows the truth, also after an interruption', async (t) => {
    const [createClient, watchStatuses] = await Promise.all([
      exampleOf('guides/clients.md', 'createClient'),
      exampleOf(PAGE, 'watchStatuses'),
    ]);
    const [first, second] = [uniqueName('user'), uniqueName('user')];
    const link = await Link.to(addressOf('main'), t);
    const client = createClient(`ws://${link.address}/connection/websocket`, {
      token: connectionToken('user'),
      minReconnectDelay: 20,
      maxReconnectDelay: 200,
    });
    t.after(() => client.close());
    const events = new Events(client, 'the WebSocket client');
    client.connect();
    await events.next('connecting');
    await events.next('connected');
    const seen = new Latest('statuses');
    const subscription = watchStatuses(client, [first], (statuses) => seen.set(names(statuses)));
    await seen.until({ [first]: 'offline' });
    const laptop = await connectedAs(t, first);
    await seen.until({ [first]: 'ready' });

    link.cut();
    await events.next('connecting');
    await laptop.rpc('status:set', { status: 'busy' });
    link.repair();
    await seen.until({ [first]: 'busy' });

    // As the page says, a client watches others by subscribing again.
    await connectedAs(t, second);
    subscription.unsubscribe();
    subscription.setData({ ids: [first, second] });
    subscription.subscribe();
    await seen.until({ [first]: 'busy', [second]: 'ready' });
    laptop.disconnect();
    await seen.until({ [first]: 'offline', [second]: 'ready' });

    // It forgets those whom it no longer watches.
    subscription.unsubscribe();
    subscription.setData({ ids: [second] });
    subscription.subscribe();
    await seen.until({ [second]: 'ready' });
  });

  test('the backend decides again when the time of its answer is over', async (t) => {
    const [first, second] = [uniqueName('user'), uniqueName('user')];
    const client = await connected(t, 'asking', { data: { backend: { answer: { result: { user: 'ann' } } } } });
    const allow = (ids) => ({ answer: { result: { ids } } });
    const backend = [{ ...allow([first, second]), extendBySeconds: 1 }, allow([second])];
    const subscription = await subscribed(client, 'status', { data: { ids: [first, second], backend } });
    const offline = { status: 'offline' };
    assert.deepEqual(subscription.start.data, { [first]: offline, [second]: offline });
    await subscription.events.next('subscribing');
    assert.equal(await subscription.events.nextCode('subscribing'), '2501 subscription expired');
    assert.deepEqual((await subscription.events.next('subscribed')).data, { [second]: offline });
    const questions = await askedBackend('subscribe', client.id, { count: 2 });
    assert.equal(questions[1].body.channel, 'status');
  });

  test('a token names whom a client may watch', async (t) => {
    const [allowed, other] = [uniqueName('user'), uniqueName('user')];
    const client = await connectedAs(t, 'ann');
    const token = subscriptionToken('ann', 'status', { ids: [allowed] });
    const { start } = await subscribed(client, 'status', { token, data: { ids: [allowed, other] } });
    assert.deepEqual(start.data, { [allowed]: { status: 'offline' } });
  });

  test('nobody sees who is hidden, except the backend', async (t) => {
    const user = uniqueName('user');
    await connectedAs(t, user, { claims: { hidden: true } });
    const watcher = await connected(t);
    const { start } = await subscribed(watcher, 'status', { data: { ids: [user] } });
    assert.deepEqual(start.data, { [user]: { status: 'offline' } });
    const statusNow = async () => {
      const response = await requestApi('main', 'status', { body: JSON.stringify({ ids: [user] }) });
      const { result } = await response.json();
      return result.statuses[user];
    };
    // Another node learns it a moment later.
    const deadline = Date.now() + PATIENCE_MS;
    while ((await statusNow()).status !== 'ready' && Date.now() < deadline) {
      await sleep(20);
    }
    assert.deepEqual(await statusNow(), { status: 'ready', hidden: true });
  });

  test('the backend hides a user, and shows them again', async (t) => {
    const user = uniqueName('robot');
    const watcher = await connected(t);
    const subscription = await subscribed(watcher, 'status', { data: { ids: [user] } });
    const next = async () => names(Object.entries((await subscription.events.next('publication')).data));
    await connectedAs(t, user);
    assert.deepEqual(await next(), { [user]: 'ready' });
    for (const [hidden, status] of [
      [true, 'offline'],
      [false, 'ready'],
    ]) {
      // No SDK has this method.
      const response = await requestApi('main', 'status_update', { body: JSON.stringify({ id: user, hidden }) });
      assert.deepEqual(await response.json(), { result: {} });
      assert.deepEqual(await next(), { [user]: status });
    }
  });

  test('errors reach the application', async (t) => {
    const client = await connectedAs(t, uniqueName('user'));
    const set = (status) => client.rpc('status:set', { status });
    assert.equal(await refused(set('offline')), '108 not available');
    assert.equal(await refused((await connected(t)).rpc('status:set', { status: 'busy' })), '103 permission denied');
  });
});
