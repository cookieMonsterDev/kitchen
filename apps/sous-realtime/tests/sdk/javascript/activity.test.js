import assert from 'node:assert/strict';

import {
  WIRES,
  apiOf,
  channelIn,
  connected,
  connectedAs,
  connectedOverLink,
  connectionToken,
  payload,
  refused,
  subscribed,
  subscriptionToken,
} from '../support/clients.js';
import { Latest } from '../support/events.js';
import { exampleOf } from '../support/examples.js';
import { ownSuite, test } from '../support/test.js';

const PAGE = 'guides/activity.md';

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
    const [startActivity, followActivity] = await Promise.all([
      exampleOf(PAGE, 'startActivity'),
      exampleOf(PAGE, 'followActivity'),
    ]);
    const channel = channelIn('activity-tests');
    const bob = await connectedAs(t, 'bob');
    const { link: linkOfAnn, client: ann } = await connectedOverLink(t, { token: connectionToken('ann') });
    const { link, client } = await connectedOverLink(t);
    await Promise.all([ann, bob, client].map((each) => subscribed(each, channel)));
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
    const { link: linkOfCleo, client: cleo } = await connectedOverLink(t, { token });
    const stopOfCleo = startActivity(cleo, channel, 'scan');
    await seen.until({ scan: ['cleo'] });
    linkOfCleo.cut();
    await seen.until({ scan: [] });
    linkOfCleo.repair();
    await seen.until({ scan: ['cleo'] });
    stopOfCleo();
    await seen.until({ scan: [] });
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
