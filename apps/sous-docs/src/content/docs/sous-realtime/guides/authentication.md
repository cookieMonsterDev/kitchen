---
title: Authentication
description: Let users connect and subscribe with tokens, or let your backend decide when they do.
order: 1
---

A connection belongs to a user, by an ID that you choose. There are three ways to find out who it is:

| | How it works | Choose it when |
| --- | --- | --- |
| [Token](#tokens) | Your backend signs a JWT, and the client connects with it | You want no request to your backend for each connection |
| [Backend](#ask-your-backend) | sous-realtime asks your backend, for example with the cookies of the user | You have sessions and do not want to issue tokens |
| [Anonymous](#anonymous-clients) | Nobody is asked, and the connection has no user | The content is public |

A client with a token always connects with that. One without a token is asked about at your backend, if you set that up, and is anonymous otherwise.

## Tokens

A token is a [JWT](https://www.rfc-editor.org/rfc/rfc7519) with the claims of Centrifugo. Make a secret and give it to both servers:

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

The client needs a function that gets a token from your backend. The SDK calls it to connect, and again when the token is about to expire:

```js
import { Centrifuge } from "centrifuge";

const client = new Centrifuge("wss://realtime.example.com/connection/websocket", {
  getToken: async () => (await fetch("/realtime-token")).text(),
});
client.connect();
```

### Claims of a connection

| Claim | Meaning |
| --- | --- |
| `sub` | The ID of the user. Without it the client is anonymous |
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

A token can also let a user subscribe to one channel. It has `sub` with the same user, and `channel`. `exp`, `expire_at` and `info` work as above, `data` is JSON for the client, and `override` changes [options of the namespace](../../reference/configuration/#namespaces) for this subscription, such as `{"presence": {"value": true}}`. For the channel `status`, `ids` lists [whom the user may watch](../status/#who-may-watch-whom). A renewed token changes the times, `info`, and in `override` only `activity`. It can take `ids` away.

```js
const subscription = client.newSubscription("chat:room-1", {
  getToken: async (context) => (await fetch(`/realtime-token?channel=${context.channel}`)).text(),
});
subscription.subscribe();
```

Your backend decides in that request whether the user may read the channel.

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

`SOUS_REALTIME_ALLOW_ANONYMOUS=true` lets clients connect without a token. Such a connection has no user, only an ID of its own. In a channel it may do what [`"everyone"` or `"subscribers"`](../channels/#who-may-do-what) may do. An app without users needs nothing else.

## Ask your backend

sous-realtime can ask your backend through HTTP when something happens. The requests are those that Centrifugo calls [proxy events](https://centrifugal.dev/docs/server/proxy), so its examples for many languages apply.

```toml
# SOUS_REALTIME_BACKEND
[connect]
url = "https://app.example.com/realtime/connect"
forward_headers = ["Cookie"]

[rpc]
url = "https://app.example.com/realtime/rpc"
```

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

`user` is missing in the question about `connect`, `channel` is there when the question is about one, and `data` is what the client sent with it. `rpc` has the `method`. `connect` has the `name` and `version` of the client, if it sent them, and the `channels` that it wants to recover.

Answer with the status `401` or `403` to refuse, or with `200` and one of these:

| Answer | Effect |
| --- | --- |
| `{"result": {…}}` | It is allowed. The fields below apply |
| `{"error": {"code": 1000, "message": "…"}}` | The command fails with this error |
| `{"disconnect": {"code": 4500, "reason": "…"}}` | The connection ends. The client comes back after codes below 3500 and between 4000 and 4499 |

A refused command fails with the error `103`. When that was `connect`, SDKs close the connection and do not come back by themselves. The questions `refresh` and `sub_refresh` belong to no command. There, a refusal, an `error` and a `disconnect` mean the same as `"expired": true`, and the client comes back.

| Question | Fields of the result |
| --- | --- |
| `connect` | `user`, `info`, `meta`, `data`, `channels`, `subs`, `hidden` and `expire_at`, as in a [token](#claims-of-a-connection), but here `"hidden": false` counts too. A result is required, and one without a `user` lets the client in as anonymous |
| `subscribe` | `info`, `data`, `expire_at`, `override` and `ids`, as in a [token for a subscription](#token-for-a-subscription) |
| `publish` | `data` replaces what the client sent. `skip_history`, `tags`, `idempotency_key`, `version` and `version_epoch` are those of the [server API](../../reference/api/#publish) |
| `rpc` | `data` for the client |
| `refresh` | `expire_at`, which is required, or `"expired": true` to end the connection. `info`, `meta` and `hidden` replace the earlier ones |
| `sub_refresh` | `expire_at`, or `"expired": true` to end the subscription. `info` replaces the earlier one |

What your backend allows until `expire_at` has to start again after that: the connection or the subscription ends, the SDK comes back by itself, and your backend gets the question `connect` or `subscribe` again. With `refresh` or `sub_refresh` it goes on without an interruption instead.

### Headers

`forward_headers` names headers of the client's request that your backend gets too, such as `Cookie`. Browsers cannot set headers for a WebSocket, so a client can send them with `connect` instead, and `forward_claimed_headers` names those. A client can write anything there. A header that your reverse proxy sets, and that your backend trusts, belongs in `forward_headers` and never in `forward_claimed_headers`. A client can have 50 headers with 6 KB together, because many HTTP servers refuse a request with 100 headers or with 8 KB of them, and your backend could then not answer. A client with more is disconnected.

### When the backend does not answer

A question may take one second, and the [configuration](../../reference/configuration/#backend) can change that. When there is no useful answer, the command fails with the temporary error `100`, and SDKs try again. A connection or a subscription whose time is over stays, and the backend is asked again a minute later. So a backend that is down ends nothing that it has allowed before. An answer with another status than `200`, `401` and `403` counts as none.

## Origins

A browser sends the cookies of your user even when the page belongs to somebody else. So a page may connect only when the server knows its origin:

```sh
SOUS_REALTIME_ALLOWED_ORIGINS="https://example.com https://*.example.com"
```

Pages that come from the same host and port as sous-realtime itself are always allowed in browsers that send `Sec-Fetch-Site`, which all current ones do. Programs that are not browsers send no origin, and are not restricted.
