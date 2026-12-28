import assert from 'node:assert/strict';
import { request } from 'node:http';

import { EventSource } from 'eventsource';
import WebSocket from 'ws';

import { WIRES, addressOf, connected, connectionToken, newClient } from '../support/clients.js';
import { within } from '../support/time.js';
import { suite, test } from '../support/test.js';

// The server `strict` trusts the pages of `https://*.example.com`, the server `main` those of nobody.

const HANDSHAKE = {
  Connection: 'Upgrade',
  Upgrade: 'websocket',
  'Sec-WebSocket-Version': '13',
  'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==',
};

/** The status and headers of an answer. `fetch` would change some of the headers of a browser. */
async function ask(server, method, path, headers) {
  const answer = new Promise((resolve, reject) => {
    const call = request(`http://${addressOf(server)}/${path}`, { method, headers });
    const finish = ({ statusCode, headers }) => {
      call.destroy();
      resolve({ status: statusCode, headers });
    };
    call.once('response', finish).once('upgrade', finish).once('error', reject);
    call.end(method === 'POST' ? '{}' : undefined);
  });
  return within(answer, () => `the answer to ${method} /${path}`);
}

async function statuses(server, headers) {
  const answers = await Promise.all([
    ask(server, 'GET', 'connection/websocket', { ...headers, ...HANDSHAKE }),
    ask(server, 'POST', 'connection/http_stream', headers),
    ask(server, 'GET', 'connection/sse?cf_connect=%7B%7D', headers),
    ask(server, 'POST', 'emulation', headers),
  ]);
  return answers.map(({ status }) => status);
}

// The emulation endpoint knows no session here, but it says so only to those that may ask.
const WELCOME = [101, 200, 200, 404];
const REFUSED = [403, 403, 403, 403];

const TRUSTED = 'https://app.example.com';

suite('the origin of a page', () => {
  for (const [what, server, headers, expected] of [
    ['a page that the server trusts', 'strict', { Origin: TRUSTED }, WELCOME],
    ['a page of another site', 'strict', { Origin: 'https://example.org' }, REFUSED],
    ['a page with another scheme', 'strict', { Origin: 'http://app.example.com' }, REFUSED],
    ['a page whose name only looks alike', 'strict', { Origin: `${TRUSTED}.example.org` }, REFUSED],
    ['a program that is no browser', 'strict', {}, WELCOME],
    ['any page where the server trusts nobody', 'main', { Origin: TRUSTED }, REFUSED],
    ['a page of the server itself', 'main', { Origin: 'https://a.org', 'Sec-Fetch-Site': 'same-origin' }, WELCOME],
    ['a page of a neighbour', 'main', { Origin: 'https://a.org', 'Sec-Fetch-Site': 'same-site' }, REFUSED],
    ['a link on another site', 'main', { 'Sec-Fetch-Site': 'cross-site', 'Sec-Fetch-Mode': 'navigate' }, REFUSED],
    ['a picture on another site', 'main', { 'Sec-Fetch-Site': 'cross-site', 'Sec-Fetch-Mode': 'no-cors' }, REFUSED],
  ]) {
    test(`${what} ${expected === WELCOME ? 'may connect' : 'is refused'}`, async () => {
      assert.deepEqual(await statuses(server, headers), expected);
    });
  }

  test('a trusted page may read the answers', async () => {
    const { headers } = await ask('strict', 'POST', 'connection/http_stream', { Origin: TRUSTED });
    assert.equal(headers['access-control-allow-origin'], TRUSTED);
    assert.equal(headers['access-control-allow-credentials'], 'true');
  });

  for (const path of ['connection/http_stream', 'emulation']) {
    test(`a trusted page may send to /${path}, and another may not`, async () => {
      const preflight = (Origin) =>
        ask('strict', 'OPTIONS', path, {
          Origin,
          'Access-Control-Request-Method': 'POST',
          'Access-Control-Request-Headers': 'content-type',
        });
      const { status, headers } = await preflight(TRUSTED);
      assert.equal(status, 204);
      assert.equal(headers['access-control-allow-origin'], TRUSTED);
      assert.equal(headers['access-control-allow-credentials'], 'true');
      assert.match(headers['access-control-allow-methods'], /POST/);
      assert.match(headers['access-control-allow-headers'], /content-type/i);
      const other = await preflight('https://example.org');
      assert.equal(other.headers['access-control-allow-origin'], undefined);
    });
  }

  for (const { transport, encoding } of WIRES) {
    test(`the SDK connects from a trusted page over ${transport} with ${encoding}, and from no other`, async (t) => {
      const options = { transport, encoding, token: connectionToken('user') };
      await connected(t, 'strict', { ...options, ...browserOn(TRUSTED) });
      const client = newClient(t, 'strict', { ...options, ...browserOn('https://example.org') });
      client.connect();
      assert.equal((await client.events.next('error')).type, 'transport');
      assert.notEqual(client.state, 'connected');
    });
  }
});

/** Options with which the SDK names a page in its requests, as a browser does by itself. */
function browserOn(Origin) {
  const fetchFromPage = (url, options) => fetch(url, { ...options, headers: { ...options.headers, Origin } });
  return {
    fetch: fetchFromPage,
    websocket: class extends WebSocket {
      constructor(url, protocols) {
        super(url, protocols, { headers: { Origin } });
      }
    },
    eventsource: class extends EventSource {
      constructor(url) {
        super(url, { fetch: fetchFromPage });
      }
    },
  };
}
