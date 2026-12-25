import assert from 'node:assert/strict';

import { UnauthorizedError } from 'centrifuge';

import {
  apiOf,
  channelIn,
  connected,
  connectedAs,
  newSubscription,
  refusedSubscription,
  subscribed,
  subscriptionToken,
  token,
  uniqueName,
} from '../support/clients.js';
import { codeOf } from '../support/events.js';
import { suite, test } from '../support/test.js';
import { secondsFromNow } from '../support/time.js';

const PERMISSION_DENIED = '103 permission denied';
const UNKNOWN_CHANNEL = '102 unknown channel';
const BAD_REQUEST = '107 bad request';

suite('subscribe without a token', () => {
  test('a client gets the messages of the channels it subscribed to, and no others', async (t) => {
    const client = await connected(t);
    const [one, other] = await Promise.all([subscribed(client, channelIn()), subscribed(client, channelIn())]);
    const api = apiOf('main');
    await api.publish({ channel: one.channel, data: 1 });
    await api.publish({ channel: other.channel, data: 2 });
    assert.equal((await other.events.next('publication')).data, 2);
    assert.equal((await one.events.next('publication')).data, 1);
    assert.deepEqual(one.events.unread('publication'), []);
    assert.deepEqual(other.events.unread('publication'), []);
  });

  test('a client that unsubscribed gets nothing more', async (t) => {
    const client = await connected(t);
    const subscription = await subscribed(client, channelIn());
    const fence = await subscribed(client, channelIn());
    subscription.unsubscribe();
    assert.equal(await subscription.events.nextCode('unsubscribed'), '0 unsubscribe called');
    await client.rpc('fence', {});
    const api = apiOf('main');
    await api.publish({ channel: subscription.channel, data: 1 });
    await api.publish({ channel: fence.channel, data: 1 });
    await fence.events.next('publication');
    assert.deepEqual(subscription.events.unread('publication'), []);
    assert.deepEqual((await api.channels({ pattern: subscription.channel })).channels, {});
  });

  test('a client can subscribe again', async (t) => {
    const client = await connected(t);
    const subscription = await subscribed(client, channelIn());
    subscription.unsubscribe();
    subscription.subscribe();
    await subscription.events.next('subscribed');
    await subscription.publish('again');
    assert.equal((await subscription.events.next('publication')).data, 'again');
  });

  test('a namespace that allows nobody', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.equal(await refusedSubscription(client, channelIn('closed')), PERMISSION_DENIED);
  });

  test('a namespace for users refuses anonymous clients', async (t) => {
    const [user, guest] = await Promise.all([connectedAs(t, 'user'), connected(t)]);
    await subscribed(user, channelIn('users'));
    assert.equal(await refusedSubscription(guest, channelIn('users')), PERMISSION_DENIED);
  });

  test('a namespace that does not exist', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.equal(await refusedSubscription(client, channelIn('nowhere')), UNKNOWN_CHANNEL);
  });

  test('a channel of a user is for this user', async (t) => {
    const user = uniqueName('user');
    const [client, other] = await Promise.all([connectedAs(t, user), connectedAs(t, 'other')]);
    const channel = `${channelIn('limited')}#${user}`;
    await subscribed(client, channel);
    assert.equal(await refusedSubscription(other, channel), PERMISSION_DENIED);
    assert.equal(await refusedSubscription(client, channelIn('limited')), PERMISSION_DENIED);
  });

  test('a channel of several users is for all of them', async (t) => {
    const [one, two] = [uniqueName('user'), uniqueName('user')];
    const channel = `${channelIn('limited')}#${one},${two}`;
    const clients = await Promise.all([connectedAs(t, one), connectedAs(t, two), connectedAs(t, 'other')]);
    await subscribed(clients[0], channel);
    await subscribed(clients[1], channel);
    assert.equal(await refusedSubscription(clients[2], channel), PERMISSION_DENIED);
  });

  test('a channel name must match the pattern of its namespace', async (t) => {
    const client = await connectedAs(t, 'user');
    await subscribed(client, `digits:${process.pid}`);
    assert.equal(await refusedSubscription(client, 'digits:letters'), BAD_REQUEST);
  });

  test('a channel name has a longest length', async (t) => {
    const client = await connected(t);
    await subscribed(client, 'a'.repeat(255));
    assert.equal(await refusedSubscription(client, 'a'.repeat(256)), BAD_REQUEST);
  });

  test('a private channel needs a token', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.equal(await refusedSubscription(client, `$${channelIn()}`), PERMISSION_DENIED);
  });
});

suite('subscribe with a token', () => {
  test('a token opens any channel, and says more about the client', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user);
    const channel = channelIn('closed');
    const subscription = await subscribed(client, channel, {
      token: subscriptionToken(user, channel, { info: { role: 'cook' }, data: { topic: 'soup' } }),
    });
    assert.deepEqual(subscription.start.data, { topic: 'soup' });
    const { presence } = await apiOf('main').presence({ channel });
    assert.deepEqual(presence[client.id].chanInfo, { role: 'cook' });
  });

  test('a token opens a private channel', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = `$${channelIn()}`;
    await subscribed(client, channel, { token: subscriptionToken('user', channel) });
  });

  test('an anonymous client can have a token', async (t) => {
    const client = await connected(t);
    const channel = channelIn('closed');
    await subscribed(client, channel, { token: token({ channel }) });
  });

  test('the SDK asks the application for a token', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('closed');
    const asked = [];
    const getToken = async (context) => {
      asked.push(context);
      return subscriptionToken('user', context.channel);
    };
    await subscribed(client, channel, { getToken });
    assert.deepEqual(asked, [{ channel }]);
  });

  test('a subscription ends when the application gives up on a token', async (t) => {
    const client = await connectedAs(t, 'user');
    const getToken = async () => {
      throw new UnauthorizedError('');
    };
    assert.equal(await refusedSubscription(client, channelIn('closed'), { getToken }), '1 unauthorized');
  });

  for (const [what, make] of [
    ['signed with another secret', (channel) => token({ sub: 'user', channel }, 'another secret')],
    ['that is no JWT', () => 'not-a-token'],
    ['for a connection', () => token({ sub: 'user' })],
  ]) {
    test(`a token ${what} is refused`, async (t) => {
      const client = await connectedAs(t, 'user');
      const channel = channelIn('closed');
      assert.equal(await refusedSubscription(client, channel, { token: make(channel) }), PERMISSION_DENIED);
    });
  }

  for (const [what, make] of [
    ['for another channel', () => subscriptionToken('user', 'closed:other')],
    ['for another user', (channel) => subscriptionToken('other', channel)],
  ]) {
    test(`a token ${what} ends the whole connection`, async (t) => {
      const client = await connectedAs(t, 'user');
      const channel = channelIn('closed');
      newSubscription(client, channel, { token: make(channel) }).subscribe();
      assert.equal(await client.events.nextCode('disconnected'), '3500 invalid token');
    });
  }

  test('a wrong token is refused also where no token is needed', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.equal(await refusedSubscription(client, channelIn(), { token: 'not-a-token' }), PERMISSION_DENIED);
  });
});

suite('subscription expiry', () => {
  test('the SDK replaces a token that expired before it was used', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('closed');
    const subscription = await subscribed(client, channel, {
      token: subscriptionToken('user', channel, { exp: secondsFromNow(-60) }),
      getToken: async () => subscriptionToken('user', channel),
    });
    const { error } = await subscription.events.next('error');
    assert.equal(codeOf(error), '109 token expired');
  });

  test('the SDK refreshes the token of an open subscription', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('closed');
    let refreshes = 0;
    const refreshed = Promise.withResolvers();
    const getToken = async () => {
      refreshes += 1;
      if (refreshes === 2) {
        refreshed.resolve();
      }
      return subscriptionToken('user', channel, { exp: secondsFromNow(2), info: { refreshes } });
    };
    const subscription = await subscribed(client, channel, {
      token: subscriptionToken('user', channel, { exp: secondsFromNow(2), info: { refreshes } }),
      getToken,
    });
    await refreshed.promise;
    await client.rpc('fence', {});
    const { presence } = await apiOf('main').presence({ channel });
    assert.ok(presence[client.id].chanInfo.refreshes >= 1);
    assert.equal(subscription.events.unread('subscribing').length, 1);
  });

  test('a subscription need not expire with its token', async (t) => {
    const client = await connectedAs(t, 'user');
    const [lasting, expiring] = [channelIn('closed'), channelIn('closed')];
    const exp = secondsFromNow(1);
    const subscription = await subscribed(client, lasting, {
      token: subscriptionToken('user', lasting, { exp, expire_at: 0 }),
    });
    const other = await subscribed(client, expiring, { token: subscriptionToken('user', expiring, { exp }) });
    // The SDK gives up on a subscription that expires when it has no way to a new token.
    assert.equal(await other.events.nextCode('unsubscribed'), '1 unauthorized');
    assert.equal(subscription.state, 'subscribed');
  });

  for (const [what, claims, secret] of [
    ['a wrong token', {}, 'another secret'],
    ['the token of another user', { sub: 'another user' }],
  ]) {
    test(`a refresh with ${what} ends the whole connection`, async (t) => {
      const client = await connectedAs(t, 'user');
      const channel = channelIn('closed');
      await subscribed(client, channel, {
        token: subscriptionToken('user', channel, { exp: secondsFromNow(2) }),
        getToken: async () => subscriptionToken('user', channel, { exp: secondsFromNow(60), ...claims }, secret),
      });
      assert.equal(await client.events.nextCode('disconnected'), '3500 invalid token');
    });
  }

  test('a refresh with an expired token ends the connection, and the SDK comes back', async (t) => {
    const client = await connectedAs(t, 'user');
    await client.events.next('connecting');
    const channel = channelIn('closed');
    let lifetimeSeconds = -60;
    const subscription = await subscribed(client, channel, {
      token: subscriptionToken('user', channel, { exp: secondsFromNow(2) }),
      getToken: async () => subscriptionToken('user', channel, { exp: secondsFromNow(lifetimeSeconds) }),
    });
    assert.equal(await client.events.nextCode('connecting'), '3006 subscription expired');
    lifetimeSeconds = 60;
    await subscription.events.next('subscribed');
  });

  test('the server ends a subscription that is not refreshed in time', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('closed');
    const answers = [new Promise(() => {}), subscriptionToken('user', channel)];
    const subscription = await subscribed(client, channel, {
      token: subscriptionToken('user', channel, { exp: secondsFromNow(1) }),
      getToken: () => answers.shift(),
    });
    await subscription.events.next('subscribing');
    // It gives the client about 25 seconds.
    assert.equal(
      await subscription.events.nextCode('subscribing', { milliseconds: 40_000 }),
      '2501 subscription expired',
    );
    await subscription.events.next('subscribed');
    assert.equal(client.events.unread('connecting').length, 1);
  });
});
