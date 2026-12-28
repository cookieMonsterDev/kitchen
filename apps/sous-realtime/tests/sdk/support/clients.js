import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';
import { env } from 'node:process';

import { Centrifuge } from 'centrifuge';
import { Centrifuge as ProtobufCentrifuge } from 'centrifuge/build/protobuf';
import { EventSource } from 'eventsource';
import { Client as ServerApi } from 'jscent';
import WebSocket from 'ws';

import { API_KEY, TOKEN_SECRET } from './configuration.js';
import { Events, codeOf } from './events.js';
import { Link } from './link.js';
import { PATIENCE_MS } from './time.js';

const { nodes, backendUrl, backendPort } = JSON.parse(env.SDK_TESTS);
export { backendUrl };

/** How the JavaScript SDK can talk to a server. SSE has no binary messages, so it needs JSON. */
export const WIRES = [
  { transport: 'websocket', encoding: 'json' },
  { transport: 'websocket', encoding: 'protobuf' },
  { transport: 'http_stream', encoding: 'json' },
  { transport: 'http_stream', encoding: 'protobuf' },
  { transport: 'sse', encoding: 'json' },
];

const turns = {};

/** An address of the server with this configuration. Its nodes take turns. */
export function addressOf(server) {
  const turn = turns[server] ?? 0;
  turns[server] = turn + 1;
  return nodes[server][turn % nodes[server].length];
}

/** The server API of a server, or of the node with the address. */
export function apiOf(server, address = addressOf(server)) {
  return new ServerApi({ apiEndpoint: `http://${address}/api`, apiKey: API_KEY });
}

/** A request to the server API without an SDK, which would refuse wrong ones itself. */
export async function requestApi(server, method, { body = '{}', headers = { 'X-API-Key': API_KEY }, ...options } = {}) {
  const url = `http://${addressOf(server)}/api/${method}`;
  return fetch(url, { method: 'POST', body: options.method === 'GET' ? undefined : body, headers, ...options });
}

/** A client of the SDK that is not connected yet. It disconnects when the test ends. */
export function newClient(t, server = 'main', options = {}) {
  const { transport = 'websocket', encoding = 'json', address = addressOf(server), ...others } = options;
  const scheme = transport === 'websocket' ? 'ws' : 'http';
  const Sdk = encoding === 'protobuf' ? ProtobufCentrifuge : Centrifuge;
  const client = new Sdk([{ transport, endpoint: `${scheme}://${address}/connection/${transport}` }], {
    websocket: WebSocket,
    eventsource: EventSource,
    emulationEndpoint: `http://${address}/emulation`,
    timeout: PATIENCE_MS,
    minReconnectDelay: 20,
    maxReconnectDelay: 200,
    ...others,
  });
  t.after(() => client.disconnect());
  client.events = new Events(client, 'the client');
  return client;
}

/** A client that is connected. `client.id` is its ID on the server. */
export async function connected(t, server, options) {
  const client = newClient(t, server, options);
  client.connect();
  client.connection = await client.events.next('connected', { unless: 'disconnected' });
  client.id = client.connection.client;
  return client;
}

/** A client of a user, who comes with a token. */
export function connectedAs(t, user, { server = 'main', claims, ...options } = {}) {
  return connected(t, server, { token: connectionToken(user, claims), ...options });
}

/** The code and reason with which a client that is refused for good ends, by the server or by the SDK. */
export async function refusedConnection(t, server, options) {
  const client = newClient(t, server, options);
  client.connect();
  return client.events.nextCode('disconnected');
}

/** The client of a user, and the network between it and a server, which the test can break. */
export async function connectedOverLink(t, { server = 'main', address = addressOf(server), ...options } = {}) {
  const link = await Link.to(address, t);
  const client = await connectedAs(t, 'user', { server, address: link.address, ...options });
  await client.events.next('connecting');
  return { link, client };
}

/** Publishes these data one after another. */
export async function publishAll(api, channel, data) {
  const batch = api.newBatch();
  data.forEach((each) => batch.publish({ channel, data: each }));
  await batch.send();
}

/** The data of the next messages of a subscription, or of a client with server-side ones. */
export async function received({ events }, count) {
  const publications = await events.take('publication', count);
  return publications.map(({ data }) => data);
}

/** A subscription that is not subscribed yet. */
export function newSubscription(client, channel, options) {
  const subscription = client.newSubscription(channel, {
    minResubscribeDelay: 20,
    maxResubscribeDelay: 200,
    ...options,
  });
  subscription.events = new Events(subscription, `the subscription to ${channel}`);
  return subscription;
}

/** A subscription that is subscribed. `subscription.start` is the context of that event. */
export async function subscribed(client, channel, options) {
  const subscription = newSubscription(client, channel, options);
  subscription.subscribe();
  subscription.start = await subscription.events.next('subscribed', { unless: 'unsubscribed' });
  return subscription;
}

/** The code and reason with which the server refuses a subscription for good. */
export async function refusedSubscription(client, channel, options) {
  const subscription = newSubscription(client, channel, options);
  subscription.subscribe();
  return subscription.events.nextCode('unsubscribed');
}

/** The code and message of the error with which a call of the SDK fails. */
export async function refused(call) {
  const outcome = await call.then(
    () => undefined,
    (error) => codeOf(error),
  );
  assert.ok(outcome, 'the server accepted a call that it should refuse');
  return outcome;
}

export function connectionToken(user, claims) {
  return token({ sub: user, ...claims });
}

export function subscriptionToken(user, channel, claims, secret) {
  return token({ sub: user, channel, ...claims }, secret);
}

/** A JWT with HMAC. */
export function token(claims, secret = TOKEN_SECRET) {
  const encoded = [{ alg: 'HS256', typ: 'JWT' }, claims].map((part) =>
    Buffer.from(JSON.stringify(part)).toString('base64url'),
  );
  const signature = createHmac('sha256', secret).update(encoded.join('.')).digest('base64url');
  return [...encoded, signature].join('.');
}

/** A name that no other test uses, in the namespace. */
export function channelIn(namespace) {
  const name = uniqueName();
  return namespace ? `${namespace}:${name}` : name;
}

let names = 0;

export function uniqueName(prefix = 'test') {
  names += 1;
  return `${prefix}-${process.pid}-${names}`;
}

/** The first questions of this kind that the backend got about a connection, once there are so many. */
export async function askedBackend(question, client, { count = 1, milliseconds = PATIENCE_MS } = {}) {
  const query = new URLSearchParams({ question, client, count });
  const signal = AbortSignal.timeout(milliseconds);
  try {
    const response = await fetch(`http://127.0.0.1:${backendPort}/?${query}`, { signal });
    return await response.json();
  } catch (error) {
    throw new Error(`the backend was not asked "${question}" ${count} times`, { cause: error });
  }
}

/** The payload as clients with this encoding take and give it. */
export function payload(encoding, value) {
  return encoding === 'protobuf' ? new TextEncoder().encode(JSON.stringify(value)) : value;
}
