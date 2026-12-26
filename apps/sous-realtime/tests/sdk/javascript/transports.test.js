import assert from 'node:assert/strict';

import {
  WIRES,
  apiOf,
  channelIn,
  connected,
  connectionToken,
  payload,
  received,
  refused,
  subscribed,
  uniqueName,
} from '../support/clients.js';
import { suite, test } from '../support/test.js';

const MANY = 300;
/** Over HTTP each call is a request of its own, and a browser would not open more connections either. */
const CALLS_AT_ONCE = 6;

for (const { transport, encoding } of WIRES) {
  const wire = { transport, encoding };

  suite(`${transport} with ${encoding}`, () => {
    test('calls and messages go both ways', async (t) => {
      const token = connectionToken('user', { info: { name: 'Ann' } });
      const client = await connected(t, 'main', { ...wire, token });
      assert.equal(client.connection.transport, transport);
      const subscription = await subscribed(client, channelIn('members'));

      await subscription.publish(payload(encoding, { text: 'from the client' }));
      const own = await subscription.events.next('publication');
      assert.deepEqual(own.data, payload(encoding, { text: 'from the client' }));
      assert.equal(own.offset, 1);
      assert.equal(own.info.client, client.id);
      assert.equal(own.info.user, 'user');

      await apiOf('main').publish({ channel: subscription.channel, data: 'from the API', tags: { kind: 'news' } });
      const { data, tags } = await subscription.events.next('publication');
      assert.deepEqual({ data, tags }, { data: payload(encoding, 'from the API'), tags: { kind: 'news' } });

      const { publications } = await subscription.history({ limit: 10 });
      assert.deepEqual(
        publications.map((publication) => publication.data),
        [payload(encoding, { text: 'from the client' }), payload(encoding, 'from the API')],
      );
      assert.deepEqual(Object.keys((await subscription.presence()).clients), [client.id]);

      const question = payload(encoding, { backend: { answer: { result: { data: { sum: 3 } } } } });
      assert.deepEqual((await client.rpc('add', question)).data, payload(encoding, { sum: 3 }));
      assert.equal(await refused(client.publish(channelIn('nowhere'), question)), '102 unknown channel');
    });

    test('many messages arrive in order, each once', async (t) => {
      const client = await connected(t, 'main', wire);
      const subscription = await subscribed(client, channelIn());
      const numbers = Array.from({ length: MANY }, (_, index) => index);
      const unsent = [...numbers];
      const publishInTurn = async () => {
        while (unsent.length > 0) {
          await subscription.publish(payload(encoding, unsent.shift()));
        }
      };
      // The calls of this lane only make the replies mix with the messages.
      const askInTurn = async () => {
        while (unsent.length > 0) {
          await client.rpc('any', payload(encoding, {}));
        }
      };
      await Promise.all([publishInTurn(), ...Array.from({ length: CALLS_AT_ONCE - 1 }, askInTurn)]);
      const expected = numbers.map((number) => payload(encoding, number));
      assert.deepEqual(await received(subscription, MANY), expected);
      assert.deepEqual(subscription.events.unread('publication'), []);
    });

    test('the server can end the connection for good', async (t) => {
      const user = uniqueName('user');
      const client = await connected(t, 'main', { ...wire, token: connectionToken(user) });
      await apiOf('main').disconnect({ user, disconnect: { code: 4500, reason: 'no more soup' } });
      assert.equal(await client.events.nextCode('disconnected'), '4500 no more soup');
    });

    test('a client that leaves is gone at once', async (t) => {
      const [client, observer] = await Promise.all([
        connected(t, 'main', { ...wire, token: connectionToken('leaves') }),
        connected(t, 'main', { token: connectionToken('stays') }),
      ]);
      const channel = channelIn('presence');
      const subscription = await subscribed(observer, channel);
      await subscribed(client, channel);
      client.disconnect();
      assert.equal((await subscription.events.next('leave')).info.client, client.id);
    });
  });
}
