---
title: Compatibility
description: The SDKs and transports that work, and what differs from Centrifugo or is missing.
order: 3
---

sous-realtime implements the client protocol and the server API of Centrifugo from their public documentation and the [schema of the protocol](https://github.com/centrifugal/protocol), so that its official SDKs work without changes. This page compares it with version 6.10.6 of the free Centrifugo. It is an independent implementation and not affiliated with Centrifugal Labs. The settings are its own, and [Moving from Centrifugo](../../guides/moving-from-centrifugo/#write-the-configuration) has the old and the new names side by side.

## SDKs

[More than 300 tests](https://github.com/cookieMonsterDev/kitchen/tree/master/apps/sous-realtime/tests/sdk) use the server with unmodified SDKs. The same tests also pass with Centrifugo, so they expect what it does. The exceptions are those for what is [only here](#only-here).

| SDK | What it uses |
| --- | --- |
| [centrifuge-js](https://github.com/centrifugal/centrifuge-js) | WebSocket and HTTP streaming with JSON and Protobuf, and SSE |
| [centrifuge-python](https://github.com/centrifugal/centrifuge-python) | WebSocket with JSON and Protobuf |
| [jscent](https://github.com/centrifugal/jscent) | The server API |
| [cent](https://github.com/centrifugal/pycent) | The server API |

Their versions are in [`package.json`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/tests/sdk/package.json) and [`requirements.in`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/tests/sdk/python/requirements.in). The other official [client SDKs](https://centrifugal.dev/docs/transports/client_sdk) and [server SDKs](https://centrifugal.dev/docs/server/server_sdks) use the same protocol and API and should work, but are not tested.

## Clients

| Feature | |
| --- | --- |
| WebSocket with JSON and Protobuf | Same |
| HTTP streaming with JSON and Protobuf, SSE | Same. The request that opens an SSE connection can only have the command `connect` |
| WebTransport, SockJS, and all unidirectional transports | Missing. Clients need an SDK with WebSocket, HTTP streaming or SSE |
| WebSocket compression | Missing |
| Order of commands | One connection's commands are done one after the other, as by default in Centrifugo. `client.concurrency` is missing. A client with many channels gets them faster with [tokens](../../guides/authentication/#token-for-a-subscription) than with a question to the backend for each |
| Limit of commands per second | On by default, with [settings of its own](../configuration/#limits). In Centrifugo it is off by default |
| `connect`, `subscribe`, `unsubscribe`, `publish`, `presence`, `presence_stats`, `history`, `rpc`, `refresh`, `sub_refresh`, ping and pong | Same |
| Size of an answer to `history` | At most about as much [as may wait for a client](../configuration/#limits), so it can have fewer messages than the client asked for. A client that reads page by page is at the end when a page is empty, and not when it is short |
| A command with several requests | The connection is closed with `3501` |
| `send`, a message without a reply | Missing. The connection is closed with `3508`, as in Centrifugo without a handler |
| Recovery of all missed messages | Same, but it is not possible when they take more than [`SOUS_REALTIME_MAX_WAITING_BYTES`](../configuration/#limits) together, 1 MiB by default |
| Headers in `connect` | At most 50 headers and 6 KB, together with those of the request that your backend gets |
| Recovery of only the latest message (`cache` mode) | Missing |
| Delta compression | Missing. Clients that ask for it get complete messages |
| Filters by tags on a subscription | Missing. The error `107` answers them, as in Centrifugo without the option |
| Map subscriptions, shared polling | Missing. The error `103` answers them |

## Only here

[Activity](../../guides/activity/), [status](../../guides/status/) and [webhooks](../../guides/webhooks/) are not in the free Centrifugo. The first two need no SDK of their own, because clients use them with RPC calls and ordinary subscriptions. The server SDKs have no functions for `status` and `status_update` of the server API, so call these with an ordinary HTTP request.

A channel in a [token](../../guides/authentication/#claims-of-a-connection) can also end before the token does, with `expire_at` in `subs`. The client then connects again with a new token.

## Channels and access

| Feature | |
| --- | --- |
| Namespaces, user-limited channels with `#` | Same. The characters cannot be changed |
| Private channels with `$` | [The `$` does not protect them](../../guides/moving-from-centrifugo/#look-at-what-behaves-differently). A channel needs a token when the option [`subscribe`](../../guides/channels/#who-may-do-what) of its namespace lets nobody in, which is the default |
| Personal channels | Same, with a setting of its own. A user gets none when the name of the channel would not be possible, or would stand for several users because of a comma. `single_connection` is missing |
| Tokens with HMAC, RSA, ECDSA and Ed25519, and JWKS | Same algorithms. A HMAC secret needs at least 32 bytes and an RSA key 2048 bits. Templates in the JWKS address and `user_id_claim` are missing |
| Claims of tokens | Same, without `caps`. When a token has both `channels` and `subs`, both count |
| [Questions to the backend](../../guides/authentication/#ask-your-backend) through HTTP, which Centrifugo calls [proxy events](https://centrifugal.dev/docs/server/proxy) | Same format, so its examples for many languages apply. All RPC methods go to one endpoint, and all namespaces to the same one |
| Backend that answers with a status | `401` and `403` refuse, and [sometimes others](../../guides/authentication/#when-the-backend-does-not-answer). Every other status except `200` is a failure |
| The same through gRPC, and `subscribe_stream` | Missing |
| `expire_at` in the answer about `connect` or `subscribe`, without the questions `refresh` or `sub_refresh` | The connection or the subscription ends at that time, and the SDK starts it again. In Centrifugo the client needs a token then |
| A connect question without a result | Always closed with `3501`. Centrifugo can let the client in as anonymous |
| Redirects of the backend | Not followed |
| Origins | Same patterns. A page from the same host is allowed without a setting when the browser says so |

## Server API

| Feature | |
| --- | --- |
| `publish`, `broadcast`, `subscribe`, `unsubscribe`, `disconnect`, `refresh`, `presence`, `presence_stats`, `history`, `history_remove`, `channels`, `info`, `batch` | Same paths, fields and codes as in [its API](https://centrifugal.dev/docs/server/server_api) |
| `delta`, `label_filter`, `all_users` | `delta` is ignored. The other two get the error `108` |
| `metrics` in `info` | Missing. [Telemetry](../../guides/telemetry/) has the numbers |
| `channels` with several nodes | Fails with the error `100` when a node does not answer, instead of leaving it out |
| The API with gRPC, the old `/api` with the method in the body, and the key as `?api_key=` | Missing |
| Codes of `disconnect` | From 3000 to 4999. Others get the error `107` |
| Data that is not JSON in answers of `history` and `presence` | The error `108`. Centrifugo answers with the status `500` |
| `join_leave` in an `override` | Has no effect without `presence`. Others only learn about clients that are in the presence |
| `subscribe` of a client that is already subscribed | Nothing changes, and it is no error. Centrifugo answers with the error `107` |
| `recover_since` of `subscribe` | Also works in a namespace without recovery. Centrifugo then ignores it. When the messages are not there any more, the client is unsubscribed with `2500` and subscribed again, so it does not miss them silently |
| Size of a batch or a `broadcast` | At most 100,000 channels, and 10,000 calls in a batch. When the replies of a batch have reached [the size of a request](../configuration/#limits), the other calls are not made and get the error `106` |
| API keys | Several, each with methods and namespaces of its own. Centrifugo has one key for everything |

## Other parts

Several nodes share what they know [through one server with Redis or Valkey](../../guides/hosting/#run-several-nodes). Redis Cluster, Sentinel, NATS, and spreading the channels over several servers are missing.

These are missing too, and not planned:

- **The web interface.** [Telemetry](../../guides/telemetry/) and the [server API](../api/#info) have the numbers.
- **Consumers** of Kafka, NATS, PostgreSQL and other queues and databases. Publish with the server API instead.
- **Push notifications.**
