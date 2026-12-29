import assert from 'node:assert/strict';

import {
  WIRES,
  addressOf,
  apiOf,
  channelIn,
  connected,
  connectedAs,
  connectionToken,
  payload,
  refused,
  subscribed,
  subscriptionToken,
} from '../support/clients.js';
import { Events, Latest } from '../support/events.js';
import { exampleOf } from '../support/examples.js';
import { Link } from '../support/link.js';
import { ownSuite, test } from '../support/test.js';

const PAGE = 'guides/activity.md';

/** What a follower learns next about the kind `repair`. */
async function nextRepairs(feed) {
  const { data } = await feed.events.next('publication');
  return data.repair;
}

ownSuite('activity', () => {
  for (const { transport, encoding } of WIRES) {
    test(`others see what a client does over ${transport} with ${encoding}`, async (t) => {
      const channel = channelIn('activity-tests');
      const [actor, follower] = await Promise.all([1, 2].map(() => connected(t, 'main', { transport, encoding })));
      await Promise.all([subscribed(actor, channel), subscribed(follower, channel)]);
      const feed = await subscribed(follower, `activity:${channel}`);
      assert.deepEqual(feed.start.data, payload(encoding, {}));

      const scan = { channel, kind: 'scan' };
      const answer = await actor.rpc('activity:set', payload(encoding, { ...scan, data: [1] }));
      assert.deepEqual(answer.data, payload(encoding, { lifetime_ms: 1000, min_interval_ms: 100 }));
      const active = [{ id: actor.id, anonymous: true, data: [1] }];
      const began = payload(encoding, { scan: { count: 1, active, ended: [] } });
      assert.deepEqual((await feed.events.next('publication')).data, began);
      actor.disconnect();
      const ended = payload(encoding, { scan: { count: 0, active: [], ended: [actor.id] } });
      assert.deepEqual((await feed.events.next('publication')).data, ended);
    });
  }

  test('the functions of the documentation show the truth, also after an interruption', async (t) => {
    const [createClient, startActivity, followActivity] = await Promise.all([
      exampleOf('guides/clients.md', 'createClient'),
      exampleOf(PAGE, 'startActivity'),
      exampleOf(PAGE, 'followActivity'),
    ]);
    const connectOverLink = async (options = {}) => {
      const link = await Link.to(addressOf('main'), t);
      const client = createClient(`ws://${link.address}/connection/websocket`, {
        minReconnectDelay: 20,
        maxReconnectDelay: 200,
        ...options,
      });
      t.after(() => client.close());
      const events = new Events(client, 'the WebSocket client');
      client.connect();
      await events.next('connected');
      return { link, client, events };
    };
    const join = async (client, channel) => {
      const sub = client.subscribe(channel);
      await new Events(sub, `the subscription to ${channel}`).next('subscribed');
      return sub;
    };
    const channel = channelIn('activity-tests');
    const bob = await connectedAs(t, 'bob');
    const { link: linkOfAnn, client: ann } = await connectOverLink({ token: connectionToken('ann') });
    const { link, client } = await connectOverLink({ token: connectionToken('user') });
    await Promise.all([subscribed(bob, channel), join(ann, channel), join(client, channel)]);
    const seen = new Latest('activity');
    followActivity(client, channel, (kinds) => {
      seen.set(Object.fromEntries([...kinds].map(([kind, { listed }]) => [kind, [...listed.keys()]])));
    });

    const stop = startActivity(ann, channel, 'scan', { page: 1 });
    await seen.until({ scan: ['ann'] });
    // This one does not renew it, so it ends first, although it began later.
    await bob.rpc('activity:set', { channel, kind: 'scan' });
    await seen.until({ scan: ['ann', 'bob'] });
    await seen.until({ scan: ['ann'] });

    link.cut();
    await seen.until({});
    link.repair();
    await seen.until({ scan: ['ann'] });
    linkOfAnn.cut();
    await seen.until({ scan: [] });
    linkOfAnn.repair();
    await seen.until({ scan: ['ann'] });
    stop();
    await seen.until({ scan: [] });

    // For this client the server has chosen the channel.
    const token = connectionToken('cleo', { channels: [channel] });
    const { link: linkOfCleo, client: cleo } = await connectOverLink({ token });
    const stopOfCleo = startActivity(cleo, channel, 'scan');
    await seen.until({ scan: ['cleo'] });
    linkOfCleo.cut();
    await seen.until({ scan: [] });
    linkOfCleo.repair();
    await seen.until({ scan: ['cleo'] });
    stopOfCleo();
    await seen.until({ scan: [] });
  });

  test('a user is active while one of their connections is', async (t) => {
    const channel = channelIn('activity-tests');
    const [first, second, other] = await Promise.all([connectedAs(t, 'robot'), connectedAs(t, 'robot'), connected(t)]);
    await Promise.all([first, second, other].map((client) => subscribed(client, channel)));
    const feed = await subscribed(other, `activity:${channel}`);
    const repair = { channel, kind: 'repair' };
    for (const [client, data] of [
      [first, 1],
      [second, 2],
    ]) {
      await client.rpc('activity:set', { ...repair, data });
      assert.deepEqual(await nextRepairs(feed), { count: 1, active: [{ id: 'robot', data }], ended: [] });
    }
    // That is no news, so the next message is about somebody else.
    await first.rpc('activity:clear', repair);
    await other.rpc('activity:set', repair);
    const anonymous = { id: other.id, anonymous: true };
    assert.deepEqual(await nextRepairs(feed), { count: 2, active: [anonymous], ended: [] });
    second.disconnect();
    assert.deepEqual(await nextRepairs(feed), { count: 1, active: [], ended: ['robot'] });
  });

  test('a large channel learns how many are active, and the names of some', async (t) => {
    const channel = channelIn('activity-tests');
    const [follower, ...actors] = await Promise.all([1, 2, 3, 4].map(() => connected(t)));
    await Promise.all([follower, ...actors].map((client) => subscribed(client, channel)));
    const feed = await subscribed(follower, `activity:${channel}`);
    const repair = { channel, kind: 'repair' };
    const [first, second, third] = actors.map(({ id }) => ({ id, anonymous: true }));
    // The namespace names 2.
    for (const [index, active] of [[first], [second], []].entries()) {
      await actors[index].rpc('activity:set', repair);
      assert.deepEqual(await nextRepairs(feed), { count: index + 1, active, ended: [] });
    }
    await actors[0].rpc('activity:clear', repair);
    assert.deepEqual(await nextRepairs(feed), { count: 2, active: [third], ended: [first.id] });
  });

  test('a client can neither say too much nor too often what it does', async (t) => {
    const client = await connected(t);
    const { channel } = await subscribed(client, channelIn('activity-tests'));
    const set = (data) => client.rpc('activity:set', { channel, kind: 'repair', data });
    // The limit is 9 bytes, with the quotation marks.
    assert.equal(await refused(set('a'.repeat(8))), '106 limit exceeded');
    await set('a'.repeat(7));
    // One may come early.
    await set(1);
    assert.equal(await refused(set(2)), '111 too many requests');
  });

  test('errors reach the application', async (t) => {
    const client = await connected(t);
    const channel = channelIn('activity-tests');
    const set = (kind) => client.rpc('activity:set', { channel, kind });
    assert.equal(await refused(set('scan')), '103 permission denied');
    await subscribed(client, channel);
    assert.equal(await refused(set('sing')), '108 not available');
    assert.equal(await refused(client.rpc('activity:set', 'scan')), '107 bad request');
  });

  test('a feed ends with the subscription to its channel', async (t) => {
    const channel = channelIn('activity-tests');
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channel);
    const feed = await subscribed(client, `activity:${channel}`);
    subscription.unsubscribe();
    assert.equal(await feed.events.nextCode('unsubscribed'), '2000 server unsubscribe');
  });

  test('a token lets a client follow a channel to which it is not subscribed', async (t) => {
    const channel = channelIn('activity-tests');
    const [actor, follower] = await Promise.all([connected(t), connectedAs(t, 'ann')]);
    const token = subscriptionToken('ann', `activity:${channel}`);
    const feed = await subscribed(follower, `activity:${channel}`, { token });
    await subscribed(actor, channel);
    await actor.rpc('activity:set', { channel, kind: 'scan' });
    assert.equal((await feed.events.next('publication')).data.scan.count, 1);
    // The backend sees the feed like any other channel.
    const { channels } = await apiOf('main').channels({ pattern: `*${channel}` });
    assert.deepEqual(new Set(Object.keys(channels)), new Set([channel, `activity:${channel}`]));
  });
});
