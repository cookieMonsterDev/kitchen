import assert from 'node:assert/strict';

import WebSocket from 'ws';

import {
  askedBackend,
  channelIn,
  connected,
  connectedAs,
  connectionToken,
  newClient,
  newSubscription,
  payload,
  received,
  refused,
  refusedConnection,
  refusedSubscription,
  subscribed,
  subscriptionToken,
  uniqueName,
} from '../support/clients.js';
import { codeOf } from '../support/events.js';
import { suite, test } from '../support/test.js';
import { secondsFromNow } from '../support/time.js';

// What the backend answers comes from the clients themselves, see `support/backend.js`.

/** A client for which the backend answers its question about the connection. */
function welcomed(t, result, options) {
  return connected(t, 'asking', { data: { backend: { answer: { result } } }, ...options });
}

/** The first question of this kind about the client, without its headers. */
async function question(kind, client) {
  const [{ body }] = await askedBackend(kind, client.id);
  return body;
}

/** The server asks about a subscription only some 25 seconds after its time is over. */
const SUBSCRIPTION_PATIENCE_MS = 45_000;

suite('the backend decides about connections', () => {
  test('it gets to know the client, and says who it is', async (t) => {
    const user = uniqueName('user');
    const answer = { result: { user, info: { name: 'Ann' }, data: { hello: 'Ann' } } };
    const data = { password: 'soup', backend: { answer } };
    const client = await connected(t, 'asking', { data, name: 'kitchen', version: '1.2' });
    assert.deepEqual(client.connection.data, { hello: 'Ann' });
    assert.deepEqual(await question('connect', client), {
      client: client.id,
      transport: 'websocket',
      protocol: 'json',
      encoding: 'json',
      name: 'kitchen',
      version: '1.2',
      data,
    });
    const subscription = await subscribed(client, channelIn());
    await subscription.publish('hello');
    const { info } = await subscription.events.next('publication');
    assert.deepEqual(info, { client: client.id, user, connInfo: { name: 'Ann' } });
  });

  test('it knows the transport and the protocol', async (t) => {
    const data = new TextEncoder().encode('{"backend":{"answer":{"result":{"user":"user"}}}}');
    const client = await connected(t, 'asking', { transport: 'http_stream', encoding: 'protobuf', data });
    const { transport, protocol, encoding } = await question('connect', client);
    assert.deepEqual(
      { transport, protocol, encoding },
      { transport: 'http_stream', protocol: 'protobuf', encoding: 'json' },
    );
  });

  test('it gets the headers that the configuration names, and no others', async (t) => {
    const headers = { 'X-From-Transport': 'transport', 'X-Other': 'other' };
    const client = await welcomed(
      t,
      { user: 'user' },
      {
        websocket: class extends WebSocket {
          constructor(url, protocols) {
            super(url, protocols, { headers });
          }
        },
        headers: { 'X-From-Client': 'client', 'X-From-Server': 'fake', 'X-Another': 'another' },
      },
    );
    const [{ headers: seen }] = await askedBackend('connect', client.id);
    assert.equal(seen['x-from-transport'], 'transport');
    assert.equal(seen['x-from-client'], 'client');
    assert.equal(seen['x-from-server'], 'static');
    assert.equal(seen['x-other'], undefined);
    assert.equal(seen['x-another'], undefined);
  });

  test('a client cannot pretend that its transport sent a header', async (t) => {
    const client = await welcomed(t, { user: 'user' }, { headers: { 'X-From-Transport': 'fake' } });
    const [{ headers }] = await askedBackend('connect', client.id);
    assert.equal(headers['x-from-transport'], undefined);
  });

  test('it can let anonymous clients in', async (t) => {
    const client = await welcomed(t, { user: '' });
    assert.equal(client.state, 'connected');
  });

  test('an answer without a result is no welcome where anonymous clients may not come', async (t) => {
    const data = { backend: { answer: {} } };
    assert.equal(await refusedConnection(t, 'asking', { data }), '3501 bad request');
  });

  test('it can refuse a client for good', async (t) => {
    const disconnect = { code: 4501, reason: 'unauthorized' };
    const data = { backend: { answer: { disconnect } } };
    assert.equal(await refusedConnection(t, 'asking', { data }), '4501 unauthorized');
  });

  test('it can refuse a client for now', async (t) => {
    const disconnect = { code: 4001, reason: 'later' };
    const client = newClient(t, 'asking', { data: { backend: { answer: { disconnect } } } });
    client.connect();
    await client.events.next('error');
    client.setData({ backend: { answer: { result: { user: 'user' } } } });
    await client.events.next('connected');
  });

  test('its own error refuses a client for good', async (t) => {
    const error = { code: 1000, message: 'kitchen closed' };
    const data = { backend: { answer: { error } } };
    assert.equal(await refusedConnection(t, 'asking', { data }), '1000 kitchen closed');
  });

  for (const [what, backend] of [
    ['fails', { status: 500 }],
    ['does not answer', { isSilent: true }],
  ]) {
    test(`the client tries again when the backend ${what}`, async (t) => {
      const client = newClient(t, 'asking', { data: { backend } });
      client.connect();
      const { error } = await client.events.next('error');
      assert.equal(codeOf(error), '100 internal server error');
      client.setData({ backend: { answer: { result: { user: 'user' } } } });
      await client.events.next('connected');
    });
  }

  test('it is not asked about a client with a token', async (t) => {
    const client = await connectedAs(t, 'user', { server: 'asking', data: { backend: { status: 500 } } });
    assert.equal(client.state, 'connected');
  });
});

suite('the backend refreshes connections', () => {
  test('it extends a connection as often as it likes, and changes the client', async (t) => {
    const lastAnswer = { extendBySeconds: 60 };
    const result = { info: { visit: 2 }, meta: { refresh: lastAnswer } };
    const meta = { refresh: { extendBySeconds: 2, answer: { result } } };
    const expiry = { expire_at: secondsFromNow(2) };
    const client = await welcomed(t, { user: 'user', info: { visit: 1 }, meta, ...expiry });
    const questions = await askedBackend('refresh', client.id, { count: 2 });
    const about = { client: client.id, transport: 'websocket', protocol: 'json', encoding: 'json', user: 'user' };
    assert.deepEqual(
      questions.map(({ body }) => body),
      [
        { ...about, meta },
        { ...about, meta: result.meta },
      ],
    );
    const subscription = await subscribed(client, channelIn());
    await subscription.publish('hello');
    assert.deepEqual((await subscription.events.next('publication')).info.connInfo, { visit: 2 });
    assert.equal(client.events.unread('connecting').length, 1);
  });

  for (const [what, refresh] of [
    ['says that it is over', { answer: { result: { expired: true } } }],
    ['names no new time', { answer: { result: {} } }],
  ]) {
    test(`a connection ends when it ${what}`, async (t) => {
      const client = await welcomed(t, { user: 'user', expire_at: secondsFromNow(2), meta: { refresh } });
      await client.events.next('connecting');
      assert.equal(await client.events.nextCode('connecting'), '3005 connection expired');
      // It is still the answer to the question about new connections, and its time is over.
      assert.equal(await client.events.nextCode('disconnected'), '110 expired');
    });
  }

  test('a connection stays when the backend fails', async (t) => {
    const expiry = { expire_at: secondsFromNow(2) };
    const client = await welcomed(t, { user: 'user', meta: { refresh: { status: 500 } }, ...expiry });
    await askedBackend('refresh', client.id);
    await client.rpc('fence', {});
    assert.equal(client.events.unread('connecting').length, 1);
  });
});

suite('the backend decides about subscriptions', () => {
  test('it gets to know the client, and says more about the subscription', async (t) => {
    const meta = { role: 'cook' };
    const client = await welcomed(t, { user: 'user', meta });
    const channel = channelIn('asked');
    const data = { backend: { answer: { result: { info: { place: 1 }, data: { topic: 'soup' } } } } };
    const subscription = await subscribed(client, channel, { data });
    assert.deepEqual(subscription.start.data, { topic: 'soup' });
    assert.deepEqual(await question('subscribe', client), {
      client: client.id,
      transport: 'websocket',
      protocol: 'json',
      encoding: 'json',
      user: 'user',
      channel,
      meta,
      data,
    });
    assert.deepEqual((await subscription.presence()).clients[client.id].chanInfo, { place: 1 });
  });

  test('an empty answer allows it', async (t) => {
    const client = await connectedAs(t, 'user');
    await subscribed(client, channelIn('asked'), { data: { backend: { answer: {} } } });
  });

  test('it can change options of the channel for the client', async (t) => {
    const client = await connectedAs(t, 'user');
    const override = { force_recovery: { value: true }, presence: { value: false } };
    const data = { backend: { answer: { result: { override } } } };
    const subscription = await subscribed(client, channelIn('asked'), { data });
    assert.equal(subscription.start.recoverable, true);
    assert.deepEqual((await subscription.presence()).clients, {});
  });

  test('it can refuse with an error of its own', async (t) => {
    const client = await connectedAs(t, 'user');
    const data = { backend: { answer: { error: { code: 1000, message: 'no table' } } } };
    assert.equal(await refusedSubscription(client, channelIn('asked'), { data }), '1000 no table');
  });

  test('it can end the connection', async (t) => {
    const client = await connectedAs(t, 'user');
    const data = { backend: { answer: { disconnect: { code: 4500, reason: 'out' } } } };
    newSubscription(client, channelIn('asked'), { data }).subscribe();
    assert.equal(await client.events.nextCode('disconnected'), '4500 out');
  });

  test('the client tries again when the backend fails', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('asked'), { data: { backend: [{ status: 500 }, {}] } });
    const { error } = await subscription.events.next('error');
    assert.equal(codeOf(error), '100 internal server error');
  });

  test('it is not asked about a client with a token', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('asked');
    const token = subscriptionToken('user', channel);
    await subscribed(client, channel, { token, data: { backend: { status: 500 } } });
  });

  test('it extends a subscription, and changes the client', async (t) => {
    const meta = { sub_refresh: { extendBySeconds: 60, answer: { result: { info: { visit: 2 } } } } };
    const client = await welcomed(t, { user: 'user', meta });
    const channel = channelIn('asked');
    const data = { backend: { extendBySeconds: 1, answer: { result: { info: { visit: 1 } } } } };
    const subscription = await subscribed(client, channel, { data });
    const [{ body }] = await askedBackend('sub_refresh', client.id, { milliseconds: SUBSCRIPTION_PATIENCE_MS });
    assert.deepEqual(body, {
      client: client.id,
      transport: 'websocket',
      protocol: 'json',
      encoding: 'json',
      user: 'user',
      channel,
      meta,
    });
    await subscription.publish('hello');
    assert.deepEqual((await subscription.events.next('publication')).info.chanInfo, { visit: 2 });
    assert.equal(subscription.events.unread('subscribing').length, 1);
  });

  test('it can end a subscription, and the client asks anew', async (t) => {
    const meta = { sub_refresh: { answer: { result: { expired: true } } } };
    const client = await welcomed(t, { user: 'user', meta });
    const data = { backend: [{ extendBySeconds: 1 }, {}] };
    const subscription = await subscribed(client, channelIn('asked'), { data });
    await subscription.events.next('subscribing');
    const code = await subscription.events.nextCode('subscribing', { milliseconds: SUBSCRIPTION_PATIENCE_MS });
    assert.equal(code, '2501 subscription expired');
    await subscription.events.next('subscribed');
    assert.equal(client.events.unread('connecting').length, 1);
  });
});

suite('the backend decides about messages of clients', () => {
  test('it gets to know the message, and can change it', async (t) => {
    const client = await welcomed(t, { user: 'user', meta: { role: 'cook' } });
    const subscription = await subscribed(client, channelIn('asked'));
    const answer = { result: { data: { text: 'better' }, tags: { checked: 'yes' } } };
    const data = { text: 'hello', backend: { answer } };
    await subscription.publish(data);
    const publication = await subscription.events.next('publication');
    assert.deepEqual(publication, {
      channel: subscription.channel,
      data: { text: 'better' },
      tags: { checked: 'yes' },
      offset: 1,
      info: { client: client.id, user: 'user' },
    });
    assert.deepEqual(await question('publish', client), {
      client: client.id,
      transport: 'websocket',
      protocol: 'json',
      encoding: 'json',
      user: 'user',
      channel: subscription.channel,
      meta: { role: 'cook' },
      data,
    });
  });

  test('an empty answer allows it', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('asked'));
    const data = { backend: { answer: {} } };
    await subscription.publish(data);
    assert.deepEqual((await subscription.events.next('publication')).data, data);
  });

  test('it can keep a message out of the history', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('asked'));
    await subscription.publish({ backend: { answer: { result: { skip_history: true } } } });
    assert.equal((await subscription.events.next('publication')).offset, undefined);
    assert.deepEqual((await subscription.history({ limit: 10 })).publications, []);
  });

  test('it can drop a message that it has seen', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('asked'));
    const once = { text: 'once', backend: { answer: { result: { idempotency_key: 'key' } } } };
    await subscription.publish(once);
    await subscription.publish(once);
    await subscription.publish('next');
    assert.deepEqual(await received(subscription, 2), [once, 'next']);
  });

  test('it can refuse a message with an error of its own', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('asked'));
    const error = { code: 1000, message: 'too salty' };
    assert.equal(await refused(subscription.publish({ backend: { answer: { error } } })), '1000 too salty');
    assert.equal(await refused(subscription.publish({ backend: { status: 500 } })), '100 internal server error');
  });

  test('it can end the connection', async (t) => {
    const client = await connectedAs(t, 'user');
    const backend = { answer: { disconnect: { code: 4500, reason: 'out' } } };
    const call = refused(client.publish(channelIn('asked'), { backend }));
    assert.equal(await client.events.nextCode('disconnected'), '4500 out');
    await call;
  });
});

suite('the backend answers calls', () => {
  test('it gets to know the call, and answers it', async (t) => {
    const client = await connectedAs(t, 'user', { claims: { meta: { role: 'cook' } } });
    const data = { a: 1, backend: { answer: { result: { data: { sum: 3 } } } } };
    assert.deepEqual(await client.rpc('add', data), { data: { sum: 3 } });
    assert.deepEqual(await question('rpc', client), {
      client: client.id,
      transport: 'websocket',
      protocol: 'json',
      encoding: 'json',
      user: 'user',
      method: 'add',
      meta: { role: 'cook' },
      data,
    });
  });

  test('it can answer nothing', async (t) => {
    const client = await connected(t);
    assert.deepEqual(await client.rpc('any', { backend: { answer: {} } }), { data: undefined });
  });

  test('it can answer with an error of its own', async (t) => {
    const client = await connected(t);
    const error = { code: 1000, message: 'burnt' };
    assert.equal(await refused(client.rpc('any', { backend: { answer: { error } } })), '1000 burnt');
  });

  test('it can end the connection', async (t) => {
    const client = await connected(t);
    const call = refused(client.rpc('any', { backend: { answer: { disconnect: { code: 4500, reason: 'out' } } } }));
    assert.equal(await client.events.nextCode('disconnected'), '4500 out');
    await call;
  });

  for (const [what, backend] of [
    ['fails', { status: 500 }],
    ['does not answer', { isSilent: true }],
  ]) {
    test(`the client gets an error when the backend ${what}`, async (t) => {
      const client = await connected(t);
      assert.equal(await refused(client.rpc('any', { backend })), '100 internal server error');
      assert.equal(client.state, 'connected');
    });
  }

  test('payloads are binary where the configuration says so', async (t) => {
    const token = connectionToken('user');
    const client = await connected(t, 'asking', { token, encoding: 'protobuf' });
    const bytes = new Uint8Array([0, 0xff, 0x7b]);
    await client.rpc('any', bytes);
    const { data, b64data, encoding } = await question('rpc', client);
    assert.deepEqual({ data, b64data, encoding }, { data: undefined, b64data: 'AP97', encoding: 'binary' });
    const answer = { result: { b64data: 'AP97' } };
    const reply = await client.rpc('any', payload('protobuf', { backend: { answer } }));
    assert.deepEqual(new Uint8Array(reply.data), bytes);
  });

  test('a server without a backend has no calls', async (t) => {
    const client = await connectedAs(t, 'user', { server: 'strict' });
    assert.equal(await refused(client.rpc('any', {})), '108 not available');
  });
});
