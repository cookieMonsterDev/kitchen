---
name: sous-realtime-clients
description: >
  Use when a browser, an app or a backend works with sous-realtime: connecting and subscribing
  clients, getToken and JWT claims, letting the backend decide who connects or subscribes,
  namespaces and permissions, publishing with the server API, idempotency keys, history, recovery
  after a lost connection, presence, errors and disconnect codes such as 100, 103, 109, 3008, 3500
  and 3501, or using centrifuge-js, centrifuge-python or another official Centrifugo SDK with it.
metadata:
  purpose: >-
    Connects clients safely, lets each one see only what it may, delivers messages from the backend,
    and handles lost connections without silent gaps.
  type: sub-skill
  library: 'sous-realtime'
  library_version: '0.1.0'
requires:
  - sous-realtime
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/authentication.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/channels.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/api.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/configuration.md'
---

# sous-realtime clients

This skill builds on `sous-realtime`. Read it first for the rules every task shares.

## Setup

1. Choose a namespace for each sort of channel, and open only what it needs:

   ```toml
   # SOUS_REALTIME_NAMESPACES
   [chat]
   history_size = 100
   history_ttl = "10m"
   presence = true
   read_presence = "subscribers"

   [news]
   subscribe = "everyone"
   ```

   `chat` has no `subscribe`, so a client needs a token for each of its channels.

2. Install the [SDK](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/compatibility/#sdks)
   in the client. For JavaScript, that is `npm install centrifuge`.
3. Give the backend the address of the server, an [API key](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/configuration/#api-keys),
   and the secret of tokens, which is `SOUS_REALTIME_TOKEN_HMAC_SECRET` on the server and has at least
   32 bytes.
4. In a browser app, allow the origin of the page with `SOUS_REALTIME_ALLOWED_ORIGINS`.

## Core Patterns

### Sign a token for a client

The backend signs it for the user who is logged in, here with [`jose`](https://www.npmjs.com/package/jose):

```js
import { SignJWT } from "jose";

const secret = new TextEncoder().encode(process.env.SOUS_REALTIME_TOKEN_HMAC_SECRET);

export function realtimeToken(userId, channel) {
  // With a channel, it lets the user subscribe to that. Check first whether they may.
  return new SignJWT({ sub: userId, ...(channel && { channel }) })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("10m")
    .sign(secret);
}
```

- `sub` is the ID of the user, as text: any person, device or service. Both kinds of tokens need the
  same one. Leave it out of both only when nothing identifies the client. It then has no status.
- `info` is what others see of the user. Put nothing private there.
- With the keys of an identity provider, use `SOUS_REALTIME_TOKEN_JWKS_URL`, and also set
  `SOUS_REALTIME_TOKEN_AUDIENCE`.

### Connect and subscribe

```js
import { Centrifuge, UnauthorizedError } from "centrifuge";

async function getToken(url) {
  const response = await fetch(url);
  if (response.status === 401 || response.status === 403) throw new UnauthorizedError();
  if (!response.ok) throw new Error("no token now"); // the SDK tries again
  return response.text();
}

const client = new Centrifuge("wss://realtime.example.com/connection/websocket", {
  getToken: () => getToken("/realtime-token"),
});
const room = client.newSubscription("chat:room-1", {
  getToken: ({ channel }) => getToken(`/realtime-token?channel=${encodeURIComponent(channel)}`),
});
room.on("subscribed", ({ wasRecovering, recovered }) => {
  if (!wasRecovering || !recovered) loadStateFromBackend();
});
room.on("publication", ({ data }) => show(data));
room.subscribe();
client.connect();
```

- Make one client for the whole app, and one subscription for each channel.
- The SDK reconnects, renews tokens and recovers by itself. Do not write that again.
- Register the event handlers before `subscribe()`. Load the state in `subscribed`, not before, or
  messages in between are lost. The state can already have a message that also arrives live, so give
  each an ID and show it once.

### Choose who may subscribe

| The channel is for…                          | Use                                                             |
| -------------------------------------------- | --------------------------------------------------------------- |
| Everybody                                    | `subscribe = "everyone"`                                        |
| Everybody who is logged in                   | `subscribe = "users"`                                           |
| Some users, and the backend knows them early | A token for the channel, and no `subscribe`. It costs no request |
| Some users, and the backend has to look      | `subscribe = "backend"`                                         |
| Exactly one user                             | `SOUS_REALTIME_PERSONAL_CHANNEL_NAMESPACE`, or `subs` in the token |

The last kind has no subscription in the client. Its events arrive at the client itself, and the
server subscribes the client again when messages may be missing. So load the state in this event, and
not only when the client connects:

```js
client.on("subscribed", (context) => {
  if (!context.recovered) loadState(context.channel);
});
```

A client without a token can also be let in by the backend, with the question `connect` and the
cookies of the user. See [Ask your backend](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/authentication/#ask-your-backend).

### Publish from the backend

```sh
curl https://realtime.internal/api/publish \
  -H "X-API-Key: $API_KEY" \
  -d '{"channel": "chat:room-1", "data": {"text": "hello"}, "idempotency_key": "message-17"}'
```

- Publish after the transaction that stored the message.
- With an `idempotency_key`, a request that timed out can be sent again without a second message.
- `broadcast` sends one message to several channels, and `batch` has several calls in one request.
- The error `100` is temporary: try again. Others need a change of the request.

### Take rights away

Call [`unsubscribe` or `disconnect`](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/api/#control-connections)
for the user when they may no longer read a channel, and stop giving out tokens for it. A token that
is out there works until it expires, so keep its time short.

### Understand codes

| Code                      | What to do                                                                     |
| ------------------------- | ------------------------------------------------------------------------------ |
| `100`, `111`              | Temporary, or too many commands. SDKs try again                                |
| `102`                     | The namespace is not configured                                                |
| `103`                     | The client may not do this. Look at the options of the namespace, and at the secret and audience of a token for the channel |
| `109`                     | The token has expired. The SDK calls `getToken`                                |
| `112`                     | The position belongs to a lost history. Load the state from the backend        |
| `3008`                    | The client reads too slowly. Send less, or smaller messages                    |
| `3500`                    | The secret or audience of the token to connect is wrong, or a token for a channel has another `sub` or `channel` |
| `3501`                    | No token, and `SOUS_REALTIME_ALLOW_ANONYMOUS` is off, or nonsense was sent      |

The [API page](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/api/#errors) lists all of them.

## Common Mistakes

- **CRITICAL — Signing a token for a channel without checking the user.** The token is the permission.
- **CRITICAL — `subscribe = "users"` or `"everyone"` for channels that need a token.** The option lets
  in clients that send none, so any user gets in by leaving the token out. Leave the option out. Set
  `publish`, `read_history` and `read_presence` to `"subscribers"` at most.
- **CRITICAL — A backend that answers questions from anybody.** The `user` in a question is only true
  when sous-realtime asks. Send a key with `headers = { X-Key = "…" }` in each table of
  `SOUS_REALTIME_BACKEND`, and refuse a request without it.
- **CRITICAL — `publish = "everyone"` or `"users"` for messages that others trust.** A client can then
  send anything, without the backend. Let it send to the backend, or use `publish = "backend"`.
- **HIGH — Loading the state before subscribing.** What is published in between is missing.
- **HIGH — Ignoring `recovered: false`.** The history was too short, and the page shows old data.
- **HIGH — Returning an empty token from `getToken` after a failure.** The SDK then gives up for good.
  Throw instead.
- **MEDIUM — `join_leave = "always"` in large channels.** Everybody gets a message for each change.
  Read `presence_stats` for a number.
- **MEDIUM — `join_leave` without `presence = true`.** The server does not start. Clients cannot read
  the presence unless `read_presence` allows it.
- **MEDIUM — A user ID that is a number in the token.** `sub` is text.

## Completion

- A client connects, subscribes and gets a message that the backend has published.
- After the network was off for some seconds, it gets what it missed, or loads the state again.
- A user who may not read a channel gets the event `unsubscribed`: with the code `103` from the server,
  or `1` when `getToken` has thrown `UnauthorizedError`.
- No API key and no secret is in the code of the client.

## References

- [Authentication](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/authentication/): claims, keys, questions to the backend, origins.
- [Channels](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/channels/): permissions, history, recovery, presence.
- [Configuration](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/configuration/#namespaces): every option of a namespace.
