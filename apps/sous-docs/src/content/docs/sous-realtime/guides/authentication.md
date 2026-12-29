---
title: Authentication
description: Let users connect and subscribe with tokens, or let your backend decide when they do.
order: 2
---

A connection belongs to a user, by an ID that you choose. The user can be a person, but also a device or a service. There are three ways to find out who it is:

| | How it works | Choose it when |
| --- | --- | --- |
| [Token](#tokens) | Your backend signs a JWT, and the client connects with it | You want no request to your backend for each connection |
| [Backend](#ask-your-backend) | sous-realtime asks your backend, for example with the cookies of the user | You have sessions and do not want to issue tokens |
| [Anonymous](#anonymous-clients) | Nobody is asked, and the connection has no user | The content is public |

A client with a token always connects with that. About one without a token, the server asks your backend if you have set that up. Otherwise the client is anonymous if you allow that, and is refused if not.

## Tokens

A token is a [JWT](https://www.rfc-editor.org/rfc/rfc7519). Make a secret, and give it to sous-realtime and to your backend:

```sh
export SOUS_REALTIME_TOKEN_HMAC_SECRET=$(openssl rand -hex 32)
```

Your backend signs a token for the user who is logged in. With [`jose`](https://www.npmjs.com/package/jose) in JavaScript:

```js
import { SignJWT } from "jose";

const secret = new TextEncoder().encode(process.env.SOUS_REALTIME_TOKEN_HMAC_SECRET);

const token = await new SignJWT({ sub: "42", info: { name: "Ann" } })
  .setProtectedHeader({ alg: "HS256" })
  .setExpirationTime("10m")
  .sign(secret);
```

The client needs a function that gets a token from your backend, both to connect and to renew before it expires. With [`createClient`](../clients/#reusable-websocket-client):

```js
async function getToken(url) {
  const response = await fetch(url);
  // The user may not have one, so the client gives up.
  if (response.status === 401 || response.status === 403) {
    throw Object.assign(new Error("unauthorized"), { unauthorized: true });
  }
  // After any other error, the client tries again.
  if (!response.ok) throw new Error(`no token: ${response.status}`);
  return response.text();
}

const client = createClient("wss://realtime.example.com/connection/websocket", {
  getToken: () => getToken("/realtime-token"),
});
client.connect();
```

Over a raw WebSocket, send the token in `connect` (`{"id": 1, "connect": {"token": "<jwt>"}}`) and send `{"id": 2, "refresh": {"token": "<jwt>"}}` before `ttl` seconds elapse. Check the HTTP status before sending a token: the server closes the connection with code `3500` if it receives the text of an error page as a token.

### Claims of a connection

| Claim | Meaning |
| --- | --- |
| `sub` | The ID of the user, as text. Without it the client is [anonymous](#anonymous-clients) |
| `exp` | The Unix time at which the token expires. The connection ends 25 seconds later, unless the client sends a new token |
| `expire_at` | Replaces `exp` as the end of the connection. `0` is never |
| `nbf` | The token is not valid before this time |
| `info` | Any JSON. Others see it in [publications](../channels/#publish) of the user and in the [presence](../channels/#presence). `b64info` has it as base64, for data that is not JSON |
| `meta` | JSON for your backend, which gets it with the questions that have [`include_meta`](../../reference/configuration/#backend). Other clients do not see it, but whoever has the token can read it |
| `channels` | A list of [channels to which the server subscribes](../channels/#channels-that-the-server-chooses) the client |
| `subs` | More of these channels, with options: an object with an object for each channel, such as `{"news": {"info": {}, "data": {}}}` |
| `hidden` | Whether others see the user as [offline](../status/#hide-somebody). Without it nothing changes, and `false` only counts when the client renews its token |
| `aud`, `iss` | Checked against `SOUS_REALTIME_TOKEN_AUDIENCE` and `SOUS_REALTIME_TOKEN_ISSUER`, if they are set |

When a client renews its token, the new times, `info` and `hidden` apply. The new token must have the same `sub`, and its `meta`, `channels` and `subs` change nothing.

### Token for a subscription

A token can also let a user subscribe to one channel. It has `sub` with the same user, if there is one, and `channel`. `exp`, `expire_at` and `info` work as above, `data` is JSON that the client gets in the event `subscribed`, and `override` changes [options of the namespace](../../reference/configuration/#namespaces) for this subscription, such as `{"presence": {"value": true}}`. For the channel `status`, `ids` lists [whom the user may watch](../status/#who-may-watch-whom). A renewed token changes the times, `info`, and in `override` only `activity`. It can take `ids` away.

With the function `getToken` from above:

```js
const subscription = client.subscribe("chat:room-1", {
  getToken: ({ channel }) => getToken(`/realtime-token?channel=${encodeURIComponent(channel)}`),
});
```

Over a raw WebSocket, pass `token` in `{"id": 2, "subscribe": {"channel": "chat:room-1", "token": "<jwt>"}}` and renew it with `sub_refresh`.

Your backend decides in that request whether the user may read the channel.

Leave the option `subscribe` out in the namespace of such channels, so that it stays `"nobody"`. It says who may subscribe **without** a token, and a client can always leave its token out. With `subscribe = "users"`, every user gets into `chat:room-1`, whatever your backend has decided. The options `publish`, `read_history` and `read_presence` can be `"subscribers"` there, but not `"users"` or `"everyone"`, which need no subscription.

### Keys

| Variable | Algorithms |
| --- | --- |
| `SOUS_REALTIME_TOKEN_HMAC_SECRET` | HS256, HS384, HS512. The secret needs at least 32 bytes, because anybody who has a token can guess a short one without the server noticing |
| `SOUS_REALTIME_TOKEN_PUBLIC_KEY` | RS and PS with 256, 384 and 512 bits, ES256, ES384, ES512 and EdDSA. PEM, also with several keys. RSA keys need at least 2048 bits |
| `SOUS_REALTIME_TOKEN_JWKS_URL` | The same, with the keys at a [JWKS](https://www.rfc-editor.org/rfc/rfc7517) endpoint of your identity provider |

To replace a secret, set the old one as `SOUS_REALTIME_TOKEN_HMAC_PREVIOUS_SECRET` until its tokens have expired.

Keys from a JWKS endpoint are loaded with the first token that needs them, and again every 5 minutes. A token with an unknown key ID causes a request too, but at most one every 5 seconds. A client whose key is not there is told that its token has expired, so it gets a new one.

An identity provider often signs tokens for several apps with the same keys. Set `SOUS_REALTIME_TOKEN_AUDIENCE` then, and `SOUS_REALTIME_TOKEN_ISSUER` if several of its customers share them. Otherwise a token for another app opens a connection here too.

The same variables with `SOUS_REALTIME_SUBSCRIPTION_TOKEN_` are for the tokens of subscriptions. Without any of them, those of connections apply.

## Anonymous clients

`SOUS_REALTIME_ALLOW_ANONYMOUS=true` lets clients connect without a token. Such a connection has no user, only an ID of its own, which is another one after each reconnect. In a channel it may do what [`"everyone"` or `"subscribers"`](../channels/#who-may-do-what) may do. It has no [status](../status/).

To let in only your own clients, leave this off and sign tokens. `sub` can be the ID of whatever the client is, such as a machine in a workshop, which then has everything that a user has. Leave `sub` out only when nothing identifies the client. It is then anonymous too, and a name in `info` tells others who it is.

## Ask your backend

sous-realtime can ask your backend through HTTP whether a client may connect, subscribe or publish, and pass on its RPC calls. The format is that of Centrifugo, so its examples for many languages apply: see [Compatibility](../../reference/compatibility/#channels-and-access).

```toml
# SOUS_REALTIME_BACKEND
[connect]
url = "https://app.example.com/realtime/connect"
headers = { X-Key = "…" }
forward_headers = ["Cookie"]

[rpc]
url = "https://app.example.com/realtime/rpc"
headers = { X-Key = "…" }
```

**Your backend has to refuse a question without the right key.** Otherwise anybody who reaches it can ask the same with a `user` of their choice, and act as this user. Make the key with `openssl rand -hex 32`, and put the configuration into a file that others cannot read, with `SOUS_REALTIME_BACKEND_FILE`.

| Table | Asked when | Turned on by |
| --- | --- | --- |
| `connect` | A client without a token connects | The table |
| `refresh` | The time of a connection is over | The table |
| `rpc` | A client calls an RPC method, except [those of the server](../../reference/api/#calls-of-clients) | The table |
| `subscribe` | A client without a token subscribes | `subscribe = "backend"` in the [namespace](../../reference/configuration/#namespaces), and [`SOUS_REALTIME_WATCH_STATUSES=backend`](../status/#who-may-watch-whom) for the channel `status` |
| `publish` | A client publishes | `publish = "backend"` in the namespace |
| `sub_refresh` | The time of a subscription is over | `backend_renews_subscriptions = true` in the namespace |

Every request is a `POST` with JSON:

```json
{
  "client": "9336a229-2400-4ebc-8c50-0a643d22e8a0",
  "transport": "websocket",
  "protocol": "json",
  "encoding": "json",
  "user": "42",
  "channel": "news",
  "data": { "text": "hello" }
}
```

`user` is missing in the question about `connect`, and empty for an anonymous client. `channel` is there when the question is about one, and `data` is what the client sent with it. `rpc` has the `method`. `connect` has the `name` and `version` of the client, if it sent them, and the `channels` that it wants to recover.

Answer with the status `401` or `403` to refuse, or with `200` and one of these:

| Answer | Effect |
| --- | --- |
| `{"result": {…}}` | It is allowed. The fields below apply |
| `{"error": {"code": 1000, "message": "…"}}` | The command fails with this error |
| `{"disconnect": {"code": 4500, "reason": "…"}}` | The connection ends. The client comes back after codes below 3500 and between 4000 and 4499 |

A refused command fails with the error `103`. When that was `connect`, clients close the connection and do not come back by themselves. The questions `refresh` and `sub_refresh` belong to no command. There, a refusal, an `error` and a `disconnect` mean the same as `"expired": true`, and the client comes back.

| Question | Fields of the result |
| --- | --- |
| `connect` | `user`, `info`, `meta`, `data`, `channels`, `subs`, `hidden` and `expire_at`, as in a [token](#claims-of-a-connection), but here `"hidden": false` counts too. A result is required, and one without a `user` lets the client in as anonymous |
| `subscribe` | `info`, `data`, `expire_at`, `override` and `ids`, as in a [token for a subscription](#token-for-a-subscription) |
| `publish` | `data` replaces what the client sent. `skip_history`, `tags`, `idempotency_key`, `version` and `version_epoch` are those of the [server API](../../reference/api/#publish) |
| `rpc` | `data` for the client |
| `refresh` | `expire_at`, which is required, or `"expired": true` to end the connection. `info`, `meta` and `hidden` replace the earlier ones |
| `sub_refresh` | `expire_at`, or `"expired": true` to end the subscription. `info` replaces the earlier one |

What your backend allows until `expire_at` has to start again after that: the connection or the subscription ends, the client comes back by itself, and your backend gets the question `connect` or `subscribe` again. With `refresh` or `sub_refresh` it goes on without an interruption instead.

### Headers

`forward_headers` names headers of the client's request that your backend gets too, such as `Cookie`. Browsers cannot set headers for a WebSocket, so a client can send them with `connect` instead, in JavaScript with the option `headers` of the client. `forward_claimed_headers` names those. A client can write anything there. A header that your reverse proxy sets, and that your backend trusts, belongs in `forward_headers` and never in `forward_claimed_headers`. A client can have 50 headers with 6 KB together, because many HTTP servers refuse a request with 100 headers or with 8 KB of them, and your backend could then not answer. A client with more is disconnected.

### When the backend does not answer

A question may take one second, and the [configuration](../../reference/configuration/#backend) can change that. When there is no useful answer, the command fails with the temporary error `100`, and clients try again. A connection or a subscription whose time is over stays, and the backend is asked again a minute later. So a backend that is down ends nothing that it has allowed before. An answer with another status than `200`, `401` and `403` counts as none.

For `refresh` and `sub_refresh`, every redirect and every other status from `400` to `499` refuses too, except `404`, `408` and `429`, which can be over soon. A client could otherwise keep its access for ever, for example when your framework sends a user who is no longer signed in to a login page, or when the client chooses a [header](#headers) that your server cannot read. So pass on only headers that say who the client is, such as `Cookie`. Answer `401` or `403`, and not `404`, for a user who no longer exists, and set no rate limit for these questions.

## Origins

A browser sends the cookies of your user even when the page belongs to somebody else. So a page may connect only when the server knows its origin:

```sh
export SOUS_REALTIME_ALLOWED_ORIGINS="https://example.com https://*.example.com"
```

Pages that come from the same host and port as sous-realtime itself are always allowed in browsers that send `Sec-Fetch-Site`, which all current ones do. Programs that are not browsers send no origin, and are not restricted.
