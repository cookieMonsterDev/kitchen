import assert from 'node:assert/strict';

import { apiOf, channelIn, connected, connectedAs, publishAll, refused, subscribed } from '../support/clients.js';
import { suite, test } from '../support/test.js';

/** Publishes the numbers from 1 to the count, so that each is equal to its offset. */
function fill(channel, count) {
  const numbers = Array.from({ length: count }, (_, index) => index + 1);
  return publishAll(apiOf('main'), channel, numbers);
}

function offsets({ publications }) {
  return publications.map((publication) => publication.offset);
}

suite('history', () => {
  test('a client reads messages with everything that belongs to them', async (t) => {
    const channel = channelIn('history');
    const client = await connectedAs(t, 'user');
    const api = apiOf('main');
    await api.publish({ channel, data: { text: 'one' }, tags: { kind: 'news' } });
    const { offset, epoch } = await api.publish({ channel, data: { text: 'two' } });
    const history = await client.history(channel, { limit: 10 });
    assert.deepEqual(history, {
      publications: [
        { channel, data: { text: 'one' }, offset: 1, tags: { kind: 'news' } },
        { channel, data: { text: 'two' }, offset: 2 },
      ],
      offset,
      epoch,
    });
  });

  test('without a limit there is only the position', async (t) => {
    const channel = channelIn('history');
    const client = await connectedAs(t, 'user');
    await fill(channel, 3);
    const { publications, offset, epoch } = await client.history(channel);
    assert.deepEqual({ publications, offset }, { publications: [], offset: 3 });
    assert.ok(epoch);
  });

  test('a client reads page by page, in both directions', async (t) => {
    const channel = channelIn('history');
    const client = await connectedAs(t, 'user');
    await fill(channel, 5);
    const first = await client.history(channel, { limit: 2 });
    const { epoch } = first;
    assert.deepEqual(offsets(first), [1, 2]);
    assert.deepEqual(offsets(await client.history(channel, { limit: 2, since: { offset: 2, epoch } })), [3, 4]);
    assert.deepEqual(offsets(await client.history(channel, { limit: 2, since: { offset: 4, epoch } })), [5]);
    assert.deepEqual(offsets(await client.history(channel, { limit: 2, since: { offset: 5, epoch } })), []);
    assert.deepEqual(offsets(await client.history(channel, { limit: 2, reverse: true })), [5, 4]);
    const back = await client.history(channel, { limit: 2, reverse: true, since: { offset: 4, epoch } });
    assert.deepEqual(offsets(back), [3, 2]);
    assert.deepEqual(offsets(await client.history(channel, { limit: -1 })), [1, 2, 3, 4, 5]);
  });

  test('a full history forgets the oldest messages', async (t) => {
    const channel = channelIn('history');
    const client = await connectedAs(t, 'user');
    await fill(channel, 13);
    const history = await client.history(channel, { limit: 100 });
    assert.deepEqual(offsets(history), [4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
    assert.equal(history.offset, 13);
    const { epoch } = history;
    // A position before the oldest message is no error here. Recovery is where the gap matters.
    assert.deepEqual(offsets(await client.history(channel, { limit: 2, since: { offset: 1, epoch } })), [4, 5]);
  });

  test('a position of another epoch is an error', async (t) => {
    const channel = channelIn('history');
    const client = await connectedAs(t, 'user');
    await fill(channel, 2);
    const since = { offset: 1, epoch: 'other' };
    assert.equal(await refused(client.history(channel, { limit: 10, since })), '112 unrecoverable position');
  });

  test('a channel without messages has a position too', async (t) => {
    const client = await connectedAs(t, 'user');
    const { publications, offset, epoch } = await client.history(channelIn('history'), { limit: 10 });
    assert.deepEqual({ publications, offset }, { publications: [], offset: 0 });
    assert.ok(epoch);
  });

  test('is only for subscribers where the namespace says so', async (t) => {
    const client = await connectedAs(t, 'user');
    const channel = channelIn('members');
    assert.equal(await refused(client.history(channel, { limit: 1 })), '103 permission denied');
    const subscription = await subscribed(client, channel);
    await subscription.publish('hello');
    const { publications } = await subscription.history({ limit: 1 });
    assert.deepEqual(publications[0], {
      channel,
      data: 'hello',
      offset: 1,
      info: { client: client.id, user: 'user' },
    });
  });

  test('a namespace that keeps none', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.equal(await refused(client.history(channelIn('users'), { limit: 1 })), '108 not available');
  });

  test('a namespace that does not exist, or allows nobody', async (t) => {
    const client = await connectedAs(t, 'user');
    assert.equal(await refused(client.history(channelIn('nowhere'))), '102 unknown channel');
    assert.equal(await refused(client.history(channelIn('closed'))), '103 permission denied');
  });

  test('a namespace for users refuses anonymous clients', async (t) => {
    const client = await connected(t);
    assert.equal(await refused(client.history(channelIn('history'))), '103 permission denied');
  });
});
