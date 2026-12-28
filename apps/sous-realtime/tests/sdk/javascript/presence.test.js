import assert from 'node:assert/strict';

import {
  apiOf,
  channelIn,
  connected,
  connectedAs,
  refused,
  subscribed,
  subscriptionToken,
} from '../support/clients.js';
import { suite, test } from '../support/test.js';

suite('presence', () => {
  test('shows who is in a channel', async (t) => {
    const channel = channelIn('presence');
    const [ann, bob, bobAgain] = await Promise.all([
      connectedAs(t, 'ann', { claims: { info: { name: 'Ann' } } }),
      connectedAs(t, 'bob'),
      connectedAs(t, 'bob'),
    ]);
    const token = subscriptionToken('ann', channel, { info: { role: 'cook' } });
    const subscription = await subscribed(ann, channel, { token });
    await Promise.all([subscribed(bob, channel), subscribed(bobAgain, channel)]);

    const { clients } = await subscription.presence();
    assert.deepEqual(new Set(Object.keys(clients)), new Set([ann.id, bob.id, bobAgain.id]));
    const { client, user, connInfo, chanInfo } = clients[ann.id];
    assert.deepEqual(
      { client, user, connInfo, chanInfo },
      {
        client: ann.id,
        user: 'ann',
        connInfo: { name: 'Ann' },
        chanInfo: { role: 'cook' },
      },
    );
    assert.deepEqual(clients[bob.id], { client: bob.id, user: 'bob' });
    assert.deepEqual(await subscription.presenceStats(), { numClients: 3, numUsers: 2 });
  });

  test('forgets a client that left', async (t) => {
    const channel = channelIn('presence');
    const [stays, unsubscribes, disconnects] = await Promise.all([1, 2, 3].map((n) => connectedAs(t, `user ${n}`)));
    const subscription = await subscribed(stays, channel);
    const leaving = await subscribed(unsubscribes, channel);
    await subscribed(disconnects, channel);
    leaving.unsubscribe();
    disconnects.disconnect();
    await subscription.events.take('leave', 2);
    assert.deepEqual(Object.keys((await subscription.presence()).clients), [stays.id]);
    assert.deepEqual(await subscription.presenceStats(), { numClients: 1, numUsers: 1 });
  });

  test('is open without a subscription where the namespace allows it', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.deepEqual(await client.presence(channelIn('presence')), { clients: {} });
    assert.deepEqual(await client.presenceStats(channelIn('presence')), { numClients: 0, numUsers: 0 });
  });

  test('is only for subscribers where the namespace says so', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('members');
    assert.equal(await refused(client.presence(channel)), '103 permission denied');
    assert.equal(await refused(client.presenceStats(channel)), '103 permission denied');
    const subscription = await subscribed(client, channel);
    assert.deepEqual(Object.keys((await subscription.presence()).clients), [client.id]);
    assert.deepEqual(await subscription.presenceStats(), { numClients: 1, numUsers: 1 });
  });

  test('a namespace that keeps none', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('users'));
    assert.equal(await refused(subscription.presence()), '108 not available');
    assert.equal(await refused(subscription.presenceStats()), '108 not available');
  });

  test('a namespace that does not exist, or allows nobody', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.equal(await refused(client.presence(channelIn('nowhere'))), '102 unknown channel');
    assert.equal(await refused(client.presence(channelIn('closed'))), '103 permission denied');
  });

  test('a namespace for users refuses anonymous clients', async (t) => {
    const client = await connected(t);
    assert.equal(await refused(client.presence(channelIn('presence'))), '103 permission denied');
  });
});

suite('join and leave', () => {
  test('subscribers see who comes and goes', async (t) => {
    const channel = channelIn('presence');
    const [ann, bob] = await Promise.all([
      connectedAs(t, 'ann'),
      connectedAs(t, 'bob', { claims: { info: { name: 'Bob' } } }),
    ]);
    const subscription = await subscribed(ann, channel);
    const info = { client: bob.id, user: 'bob', connInfo: { name: 'Bob' } };
    const other = await subscribed(bob, channel);
    // Everybody also sees its own arrival.
    assert.equal((await subscription.events.next('join')).info.client, ann.id);
    assert.deepEqual(await subscription.events.next('join'), { channel, info });
    other.unsubscribe();
    assert.deepEqual(await subscription.events.next('leave'), { channel, info });
  });

  test('a client asks for them where the namespace does not send them by itself', async (t) => {
    const channel = channelIn('joins');
    const [asks, silent, visitor] = await Promise.all([1, 2, 3].map((n) => connectedAs(t, `user ${n}`)));
    const subscription = await subscribed(asks, channel, { joinLeave: true });
    const without = await subscribed(silent, channel);
    await subscribed(visitor, channel);
    const joins = await subscription.events.take('join', 3);
    assert.deepEqual(
      joins.map(({ info }) => info.client),
      [asks.id, silent.id, visitor.id],
    );
    visitor.disconnect();
    assert.equal((await subscription.events.next('leave')).info.client, visitor.id);
    await apiOf('main').publish({ channel, data: 'fence' });
    await without.events.next('publication');
    assert.deepEqual([...without.events.unread('join'), ...without.events.unread('leave')], []);
  });

  test('a namespace without them sends none', async (t) => {
    const channel = channelIn('users');
    const [asks, visitor] = await Promise.all([connectedAs(t, 'user'), connectedAs(t, 'visitor')]);
    const subscription = await subscribed(asks, channel, { joinLeave: true });
    await subscribed(visitor, channel);
    await visitor.publish(channel, 'fence');
    await subscription.events.next('publication');
    assert.deepEqual(subscription.events.unread('join'), []);
  });
});
