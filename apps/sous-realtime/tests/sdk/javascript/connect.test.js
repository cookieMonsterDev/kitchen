import assert from 'node:assert/strict';

import { UnauthorizedError } from 'centrifuge';

import {
  apiOf,
  channelIn,
  connected,
  connectedAs,
  connectionToken,
  refusedConnection,
  subscribed,
  token,
  uniqueName,
} from '../support/clients.js';
import { codeOf } from '../support/events.js';
import { ownSuite, suite, test } from '../support/test.js';
import { secondsFromNow } from '../support/time.js';

/** Who the server thinks the client is: others see it in the messages that the client publishes. */
async function identity(client) {
  const subscription = await subscribed(client, channelIn());
  await subscription.publish('hello');
  const { info } = await subscription.events.next('publication');
  return info;
}

suite('connect without a token', () => {
  test('an anonymous client connects where the server allows it', async (t) => {
    const client = await connected(t);
    assert.match(client.id, /^[0-9a-f-]{36}$/);
    assert.deepEqual(await identity(client), { client: client.id, user: '' });
  });

  test('each connection has its own ID', async (t) => {
    const [one, other] = await Promise.all([connected(t), connected(t)]);
    assert.notEqual(one.id, other.id);
  });

  test('an anonymous client is refused where the server does not allow it', async (t) => {
    assert.equal(await refusedConnection(t, 'strict'), '3501 bad request');
  });
});

suite('connect with a token', () => {
  test('the token says who the client is', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user, { server: 'strict', claims: { info: { name: 'Ann' } } });
    assert.deepEqual(await identity(client), { client: client.id, user, connInfo: { name: 'Ann' } });
  });

  test('a token without a user is for an anonymous client', async (t) => {
    const client = await connected(t, 'strict', { token: token({ info: { name: 'Guest' } }) });
    assert.deepEqual(await identity(client), { client: client.id, user: '', connInfo: { name: 'Guest' } });
  });

  test('the SDK asks the application for a token when it has none', async (t) => {
    const user = uniqueName('user');
    const client = await connected(t, 'strict', { getToken: async () => connectionToken(user) });
    assert.equal((await identity(client)).user, user);
  });

  test('the SDK asks again when the application could not get a token', async (t) => {
    let attempts = 0;
    const getToken = async () => {
      attempts += 1;
      if (attempts === 1) {
        throw new Error('no network');
      }
      return connectionToken('user');
    };
    const client = await connected(t, 'strict', { getToken });
    assert.equal(client.events.unread('error')[0].type, 'connectToken');
    assert.equal(attempts, 2);
  });

  test('the client stays away when the application gives up on a token', async (t) => {
    const getToken = async () => {
      throw new UnauthorizedError('');
    };
    assert.equal(await refusedConnection(t, 'strict', { getToken }), '1 unauthorized');
  });

  for (const [what, wrongToken] of [
    ['signed with another secret', token({ sub: 'user' }, 'another secret')],
    ['that is no JWT', 'not-a-token'],
    ['without a signature', `${connectionToken('user').split('.').slice(0, 2).join('.')}.`],
    ['without an algorithm', unsignedToken({ sub: 'user' })],
  ]) {
    test(`a token ${what} ends the connection for good`, async (t) => {
      assert.equal(await refusedConnection(t, 'strict', { token: wrongToken }), '3500 invalid token');
    });
  }

  test('a wrong token is refused also where anonymous clients may come', async (t) => {
    const wrongToken = token({ sub: 'user' }, 'another secret');
    assert.equal(await refusedConnection(t, 'main', { token: wrongToken }), '3500 invalid token');
  });
});

suite('connection expiry', () => {
  test('the SDK replaces a token that expired before it was used', async (t) => {
    const user = uniqueName('user');
    const client = await connected(t, 'strict', {
      token: connectionToken(user, { exp: secondsFromNow(-60) }),
      getToken: async () => connectionToken(user, { exp: secondsFromNow(60) }),
    });
    const { error } = await client.events.next('error');
    assert.equal(codeOf(error), '109 token expired');
    assert.equal((await identity(client)).user, user);
  });

  test('a token that is not valid yet counts as expired', async (t) => {
    const client = await connected(t, 'strict', {
      token: connectionToken('user', { nbf: secondsFromNow(60) }),
      getToken: async () => connectionToken('user'),
    });
    const { error } = await client.events.next('error');
    assert.equal(codeOf(error), '109 token expired');
  });

  test('an expired token that nobody can replace ends the connection', async (t) => {
    const expired = connectionToken('user', { exp: secondsFromNow(-60) });
    assert.equal(await refusedConnection(t, 'strict', { token: expired }), '1 unauthorized');
  });

  test('the SDK refreshes the token of an open connection', async (t) => {
    const user = uniqueName('user');
    let refreshes = 0;
    const refreshed = Promise.withResolvers();
    const getToken = async () => {
      refreshes += 1;
      if (refreshes === 2) {
        refreshed.resolve();
      }
      return connectionToken(user, { exp: secondsFromNow(2), info: { refreshes } });
    };
    const client = await connected(t, 'strict', {
      token: connectionToken(user, { exp: secondsFromNow(2), info: { refreshes } }),
      getToken,
    });
    await refreshed.promise;
    // It took over the user info of the first new token, and has not lost the connection.
    const { connInfo, client: id } = await identity(client);
    assert.ok(connInfo.refreshes >= 1);
    assert.equal(id, client.id);
    assert.equal(client.events.unread('connecting').length, 1);
  });

  test('a connection need not expire with its token', async (t) => {
    const exp = secondsFromNow(1);
    const client = await connectedAs(t, 'user', { claims: { exp, expire_at: 0 } });
    const expiring = await connectedAs(t, 'user', { claims: { exp } });
    // The SDK gives up on a connection that expires when it has no way to a new token.
    assert.equal(await expiring.events.nextCode('disconnected'), '1 unauthorized');
    assert.equal(client.state, 'connected');
  });

  for (const [what, claims, secret] of [
    ['a wrong token', {}, 'another secret'],
    ['the token of another user', { sub: 'another user' }],
  ]) {
    test(`a refresh with ${what} ends the connection`, async (t) => {
      const user = uniqueName('user');
      const client = await connected(t, 'strict', {
        token: connectionToken(user, { exp: secondsFromNow(2) }),
        getToken: async () => token({ sub: user, exp: secondsFromNow(60), ...claims }, secret),
      });
      assert.equal(await client.events.nextCode('disconnected'), '3500 invalid token');
    });
  }

  test('the server closes a connection that is not refreshed in time', async (t) => {
    const user = uniqueName('user');
    const neverAnswers = () => new Promise(() => {});
    const client = await connected(t, 'main', {
      token: connectionToken(user, { exp: secondsFromNow(1) }),
      getToken: neverAnswers,
    });
    await client.events.next('connecting');
    // It gives the client about 25 seconds.
    assert.equal(await client.events.nextCode('connecting', { milliseconds: 40_000 }), '3005 connection expired');
  });

  test('the server API can expire a connection', async (t) => {
    const user = uniqueName('user');
    const client = await connectedAs(t, user);
    await client.events.next('connecting');
    await apiOf('main').refresh({ user, expired: true });
    assert.equal(await client.events.nextCode('connecting'), '3005 connection expired');
    // The SDK comes back, with the token that it has.
    await client.events.next('connected');
  });
});

ownSuite('expiry within a token', () => {
  test('the SDK gets a new token when a channel in it has ended', async (t) => {
    const [user, channel] = [uniqueName('user'), channelIn('closed')];
    const withChannel = (expireAt) => connectionToken(user, { subs: { [channel]: { expire_at: expireAt } } });
    const client = await connected(t, 'main', {
      token: withChannel(secondsFromNow(2)),
      getToken: async () => withChannel(secondsFromNow(60)),
    });
    await client.events.next('connecting');
    assert.equal(await client.events.nextCode('connecting'), '3006 subscription expired');
    const { error } = await client.events.next('error');
    assert.equal(codeOf(error), '109 token expired');
    await client.events.next('connected', { unless: 'disconnected' });
  });
});

/** A token that asks the server to trust it. */
function unsignedToken(claims) {
  const parts = [{ alg: 'none', typ: 'JWT' }, claims].map((part) =>
    Buffer.from(JSON.stringify(part)).toString('base64url'),
  );
  return `${parts.join('.')}.`;
}
