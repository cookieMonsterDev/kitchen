import assert from 'node:assert/strict';

import { WIRES, channelIn, connectedAs, connectedOverLink, subscribed } from '../support/clients.js';
import { suite, test } from '../support/test.js';

// The server `strict` sends a ping every 2 seconds and waits 1 second for the pong.
suite('pings', () => {
  for (const { transport, encoding } of WIRES) {
    const wire = `${transport} with ${encoding}`;

    test(`a client that says nothing stays connected by its pongs over ${wire}`, async (t) => {
      const quiet = await connectedAs(t, 'quiet', { server: 'strict', transport, encoding });
      const { client: silent, link } = await connectedOverLink(t, { server: 'strict' });
      link.silenceClient();
      // By then the quiet client was asked twice.
      await silent.events.next('connecting');
      assert.equal(quiet.state, 'connected');
      assert.equal(quiet.events.unread('connecting').length, 1);
    });

    test(`the SDK reconnects when the server falls silent over ${wire}`, async (t) => {
      const options = { server: 'strict', transport, encoding, maxServerPingDelay: 500 };
      const { link, client } = await connectedOverLink(t, options);
      link.silenceNode();
      assert.equal(await client.events.nextCode('connecting'), '2 no ping');
      await client.events.next('connected');
    });
  }

  test('the server ends a connection without pongs, and the client is gone', async (t) => {
    const { client, link } = await connectedOverLink(t, { server: 'strict' });
    const subscription = await subscribed(client, channelIn());
    link.silenceClient();
    assert.equal(await client.events.nextCode('connecting'), '3012 no pong');
    await subscription.events.next('subscribed');
  });
});
