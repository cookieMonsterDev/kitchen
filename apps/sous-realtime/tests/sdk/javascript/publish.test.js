import assert from 'node:assert/strict';

import {
  apiOf,
  channelIn,
  connected,
  connectedAs,
  payload,
  publishAll,
  received,
  refused,
  subscribed,
  subscriptionToken,
  uniqueName,
} from '../support/clients.js';
import { suite, test } from '../support/test.js';

/** More than a server or an SDK keeps in one buffer. */
const MANY = 1000;
const NUMBERS = Array.from({ length: MANY }, (_, index) => index);

suite('publish', () => {
  test('the messages of a client reach all subscribers, also itself', async (t) => {
    const channel = channelIn('users');
    const [ann, bob] = await Promise.all([
      connectedAs(t, 'ann', { claims: { info: { name: 'Ann' } } }),
      connectedAs(t, 'bob'),
    ]);
    const [own, other] = await Promise.all([subscribed(ann, channel), subscribed(bob, channel)]);
    await own.publish({ text: 'hello' });
    const expected = {
      channel,
      data: { text: 'hello' },
      info: { client: ann.id, user: 'ann', connInfo: { name: 'Ann' } },
    };
    assert.deepEqual(await own.events.next('publication'), expected);
    assert.deepEqual(await other.events.next('publication'), expected);
  });

  test('a message shows what the subscription token says about its author', async (t) => {
    const channel = channelIn('users');
    const client = await connectedAs(t, 'ann');
    const token = subscriptionToken('ann', channel, { info: { role: 'cook' } });
    const subscription = await subscribed(client, channel, { token });
    await subscription.publish('hello');
    const { info } = await subscription.events.next('publication');
    assert.deepEqual(info, { client: client.id, user: 'ann', chanInfo: { role: 'cook' } });
  });

  test('a message of the server API has no author', async (t) => {
    const client = await connected(t);
    const subscription = await subscribed(client, channelIn());
    await apiOf('main').publish({ channel: subscription.channel, data: { text: 'hello' }, tags: { kind: 'news' } });
    assert.deepEqual(await subscription.events.next('publication'), {
      channel: subscription.channel,
      data: { text: 'hello' },
      tags: { kind: 'news' },
    });
  });

  test('any JSON arrives as it was sent', async (t) => {
    const client = await connected(t);
    const subscription = await subscribed(client, channelIn());
    const values = [null, false, 0, -1.5, '', 'Борщ 🍲\n"', [], [1, [2]], {}, { a: { b: null } }];
    for (const value of values) {
      await subscription.publish(value);
    }
    assert.deepEqual(await received(subscription, values.length), values);
  });

  test('binary data arrives as it was sent', async (t) => {
    const client = await connectedAs(t, 'user', { encoding: 'protobuf' });
    const subscription = await subscribed(client, channelIn('binary'));
    const bytes = Uint8Array.from({ length: 256 }, (_, index) => index);
    await subscription.publish(bytes);
    assert.deepEqual(new Uint8Array((await subscription.events.next('publication')).data), bytes);
    const b64data = Buffer.from(bytes).toString('base64');
    await apiOf('main').publish({ channel: subscription.channel, b64data });
    assert.deepEqual(new Uint8Array((await subscription.events.next('publication')).data), bytes);
  });

  test('a client with JSON cannot get binary data', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('binary'));
    const b64data = Buffer.from([0xff, 0]).toString('base64');
    await apiOf('main').publish({ channel: subscription.channel, b64data });
    assert.equal(await client.events.nextCode('disconnected'), '3506 inappropriate protocol');
  });

  test('a namespace with JSON refuses binary data', async (t) => {
    const client = await connectedAs(t, 'user', { encoding: 'protobuf' });
    const channel = channelIn('json');
    assert.equal(await refused(client.publish(channel, new Uint8Array([0xff, 0]))), '107 bad request');
    const b64data = Buffer.from([0xff, 0]).toString('base64');
    await assert.rejects(apiOf('main').publish({ channel, b64data }), { code: 107, serverMessage: 'bad request' });
    await client.publish(channel, new TextEncoder().encode('{}'));
  });

  test('a client can publish without a subscription where the namespace allows it', async (t) => {
    const [client, reader] = await Promise.all([connectedAs(t, 'user'), connectedAs(t, 'reader')]);
    const subscription = await subscribed(reader, channelIn('users'));
    await client.publish(subscription.channel, 'hello');
    assert.equal((await subscription.events.next('publication')).info.client, client.id);
  });

  test('a namespace for subscribers refuses the others', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('members');
    assert.equal(await refused(client.publish(channel, 'hello')), '103 permission denied');
    const subscription = await subscribed(client, channel);
    await subscription.publish('hello');
    await subscription.events.next('publication');
  });

  test('a namespace that allows nobody to publish', async (t) => {
    const client = await connectedAs(t, 'user');
    const subscription = await subscribed(client, channelIn('history'));
    assert.equal(await refused(subscription.publish('hello')), '103 permission denied');
  });

  test('a namespace for users refuses anonymous clients', async (t) => {
    const client = await connected(t);
    assert.equal(await refused(client.publish(channelIn('users'), 'hello')), '103 permission denied');
  });

  test('a namespace that does not exist', async (t) => {
    const client = await connected(t);
    assert.equal(await refused(client.publish(channelIn('nowhere'), 'hello')), '102 unknown channel');
  });

  test('a channel of another user', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = `${channelIn('limited')}#${uniqueName('user')}`;
    assert.equal(await refused(client.publish(channel, 'hello')), '103 permission denied');
  });

  for (const encoding of ['json', 'protobuf']) {
    test(`many messages of a client arrive in order with ${encoding}, each once`, async (t) => {
      const [author, reader] = await Promise.all([connected(t, 'main', { encoding }), connected(t)]);
      const subscription = await subscribed(reader, channelIn());
      await Promise.all(NUMBERS.map((number) => author.publish(subscription.channel, payload(encoding, number))));
      assert.deepEqual(await received(subscription, MANY), NUMBERS);
      assert.deepEqual(subscription.events.unread('publication'), []);
    });
  }

  test('many messages of the server API arrive in order at every client, each once', async (t) => {
    const channel = channelIn('stream');
    const clients = await Promise.all(Array.from({ length: 10 }, () => connectedAs(t, 'reader')));
    const subscriptions = await Promise.all(clients.map((client) => subscribed(client, channel)));
    await publishAll(apiOf('main'), channel, NUMBERS);
    for (const subscription of subscriptions) {
      const publications = await subscription.events.take('publication', MANY);
      const seen = publications.map(({ data, offset }) => ({ data, offset }));
      const expected = NUMBERS.map((number) => ({ data: number, offset: number + 1 }));
      assert.deepEqual(seen, expected);
      assert.deepEqual(subscription.events.unread('publication'), []);
    }
  });

  test('a message of 60 kB arrives, and one that is too large ends the connection', async (t) => {
    const client = await connected(t);
    const subscription = await subscribed(client, channelIn());
    const text = 'x'.repeat(60_000);
    await subscription.publish(text);
    assert.equal((await subscription.events.next('publication')).data, text);
    const tooLarge = refused(subscription.publish('x'.repeat(70_000)));
    assert.equal(await client.events.nextCode('disconnected'), '3 message size limit exceeded');
    assert.equal(await tooLarge, '11 connection closed');
  });
});
