---
title: Compatibility
description: What works as in Centrifugo, what differs, and what is missing.
order: 3
---

sous-realtime implements the client protocol and the server API of Centrifugo from their public documentation, so that its official SDKs work without changes. This page compares it with version 6.10.6 of the free Centrifugo. It is an independent project and not affiliated with Centrifugal Labs.

## SDKs

[More than 270 tests](https://github.com/cookieMonsterDev/kitchen/tree/master/apps/sous-realtime/tests/sdk) use the server with unmodified SDKs. The same tests also pass with Centrifugo, so they expect what it does. The exceptions are those for what is [only here](#only-here).

| SDK | Version | What it uses |
| --- | --- | --- |
| [centrifuge-js](https://github.com/centrifugal/centrifuge-js) | 5.8.0 | WebSocket and HTTP streaming with JSON and Protobuf, and SSE |
| [centrifuge-python](https://github.com/centrifugal/centrifuge-python) | 0.7.0 | WebSocket with JSON and Protobuf |
| [jscent](https://github.com/centrifugal/jscent) | 1.0.0 | The server API |
| [cent](https://github.com/centrifugal/pycent) | 6.0.0 | The server API |

The other official SDKs speak the same protocol and should work, but are not tested.

## Clients

| Feature | |
| --- | --- |
| WebSocket with JSON and Protobuf | Same |
| HTTP streaming with JSON and Protobuf, SSE | Same. The request that opens an SSE connection can only have the command `connect` |
| WebTransport, SockJS, and all unidirectional transports | Missing |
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

## Channels and access

| Feature | |
| --- | --- |
| Namespaces, user-limited channels with `#` | Same. The characters cannot be changed |
| Private channels with `$` | The `$` means nothing. A channel needs a token when the option [`subscribe`](../../guides/channels/#who-may-do-what) of its namespace lets nobody in, which is the default. The name of a namespace cannot have a `$`, so rename channels such as `$chat:1` |
| Personal channels | Same, with a setting of its own. A user gets none when the name of the channel would not be possible, or would stand for several users because of a comma. `single_connection` is missing |
| Tokens with HMAC, RSA, ECDSA and Ed25519, and JWKS | Same algorithms. A HMAC secret needs at least 32 bytes and an RSA key 2048 bits. Templates in the JWKS address and `user_id_claim` are missing |
| Claims of tokens | Same, without `caps`. When a token has both `channels` and `subs`, both count. When a channel in `subs` has an `expire_at`, the client connects again at that time, with a new token |
| Questions to the backend (proxy events) through HTTP | Same format. All RPC methods go to one endpoint, and all namespaces to the same one |
| Backend that answers with a status | `401` and `403` refuse. Every other status except `200` is a failure |
| The same through gRPC, and `subscribe_stream` | Missing |
| `expire_at` in the answer about `connect` or `subscribe`, without the questions `refresh` or `sub_refresh` | The connection or the subscription ends at that time, and the SDK starts it again. In Centrifugo the client needs a token then |
| A connect question without a result | Always closed with `3501`. Centrifugo can let the client in as anonymous |
| Redirects of the backend | Not followed |
| Origins | Same patterns. A page from the same host is allowed without a setting when the browser says so |

## Server API

| Feature | |
| --- | --- |
| `publish`, `broadcast`, `subscribe`, `unsubscribe`, `disconnect`, `refresh`, `presence`, `presence_stats`, `history`, `history_remove`, `channels`, `info`, `batch` | Same paths, fields and codes |
| `delta`, `label_filter`, `all_users` | `delta` is ignored. The other two get the error `108` |
| `metrics` in `info` | Missing. [Telemetry](../../guides/telemetry/) has the numbers |
| `channels` with several nodes | Fails with the error `100` when a node does not answer, instead of leaving it out |
| The API with gRPC, the old `/api` with the method in the body, and the key as `?api_key=` | Missing |
| Codes of `disconnect` | From 3000 to 4999. Others get the error `107` |
| Data that is not JSON in answers of `history` and `presence` | The error `108`. Centrifugo answers with the status `500` |
| `join_leave` in an `override` | Has no effect without `presence`. Others only learn about clients that are in the presence |
| `subscribe` of a client that is already subscribed | Nothing changes, and the answer is the same |
| `recover_since` of `subscribe` | Also works in a namespace without recovery. Centrifugo then ignores it. When the messages are not there any more, the client is unsubscribed with `2500` and subscribed again, so it does not miss them silently |
| Size of a batch or a `broadcast` | At most 100,000 channels, and 10,000 calls in a batch. When the replies of a batch have reached [the size of a request](../configuration/#limits), the other calls are not made and get the error `106` |
| API keys | Several, each with methods and namespaces of its own. Centrifugo has one key for everything |

## Settings

The settings are those of sous-realtime. For somebody who knows Centrifugo, this is what became of the options of a namespace:

| Centrifugo | sous-realtime |
| --- | --- |
| `allow_subscribe_for_client`, `allow_subscribe_for_anonymous`, `subscribe_proxy_enabled` | `subscribe` |
| `allow_publish_for_client`, `allow_publish_for_anonymous`, `allow_publish_for_subscriber`, `publish_proxy_enabled` | `publish` |
| `allow_history_for_client`, `allow_history_for_anonymous`, `allow_history_for_subscriber` | `read_history` |
| `allow_presence_for_client`, `allow_presence_for_anonymous`, `allow_presence_for_subscriber` | `read_presence` |
| `force_recovery`, `allow_recovery` | `recovery`, which is on with every history |
| `force_positioning`, `allow_positioning` | None. Recovery includes it |
| `join_leave`, `force_push_join_leave` | `join_leave` with `"requested"` or `"always"` |
| `allow_user_limited_channels` | `user_limited_channels` |
| `sub_refresh_proxy_enabled` | `backend_renews_subscriptions` |
| `channel_regex` | `name_pattern` |
| `publication_data_format` | `data_format`, where `json` is the default. In Centrifugo, a client can publish anything by default, also what clients with JSON cannot receive |
| `history_meta_ttl` | `position_ttl` |
| `history_max_publication_limit`, `recovery_max_publication_limit` | `max_history_page`, `max_recovered` |
| `presence`, `history_size`, `history_ttl` | Same |
| All others | Missing |

And of the options of a question to the backend:

| Centrifugo | sous-realtime |
| --- | --- |
| `endpoint`, `timeout` | `url`, `timeout` |
| `http_headers`, `emulated_headers`, `http.static_headers` | `forward_headers`, `forward_claimed_headers`, `headers` |
| `include_connection_meta`, `binary_encoding` | `include_meta`, `base64` |
| `http.status_to_code_transforms` | None. `401` and `403` refuse |

[Configuration](../configuration/) lists everything.

## Other parts

Several nodes share what they know [through one server with Redis or Valkey](../../guides/hosting/#run-several-nodes). Redis Cluster, Sentinel, and spreading the channels over several servers are missing.

The web interface, push notifications, consumers of queues and databases, and NATS are missing, and are not planned. Neither are the features of Centrifugo PRO.
