---
title: Compatibility
description: What works as in Centrifugo, what differs, and what is missing.
order: 3
---

sous-realtime implements the client protocol and the server API of Centrifugo from their public documentation, so that its official SDKs work without changes. This page compares it with version 6.10.6 of the free Centrifugo. It is an independent project and not affiliated with Centrifugal Labs.

## SDKs

[More than 270 tests](https://github.com/cookieMonsterDev/kitchen/tree/master/apps/sous-realtime/tests/sdk) use the server with unmodified SDKs. The same tests also pass with Centrifugo, so they expect what it does.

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

## Channels and access

| Feature | |
| --- | --- |
| Namespaces, private channels with `$`, user-limited channels with `#` | Same. The characters cannot be changed |
| Personal channels | Same, with a setting of its own. A user gets none when the name of the channel would not be possible, or would stand for several users because of a comma. `single_connection` is missing |
| Tokens with HMAC, RSA, ECDSA and Ed25519, and JWKS | Same algorithms. A HMAC secret needs at least 32 bytes and an RSA key 2048 bits. Templates in the JWKS address and `user_id_claim` are missing |
| Claims of tokens | Same, without `caps`, which needs Centrifugo PRO |
| Questions to the backend (proxy events) through HTTP | Same format. All RPC methods go to one endpoint, and all namespaces to the same one |
| The same through gRPC, and `subscribe_stream` | Missing |
| A connect question without a result | Always closed with `3501`. Centrifugo can let the client in as anonymous |
| Redirects of the backend | Not followed |
| Origins | Same patterns. A page from the same host is allowed without a setting when the browser says so |

## Server API

| Feature | |
| --- | --- |
| `publish`, `broadcast`, `subscribe`, `unsubscribe`, `disconnect`, `refresh`, `presence`, `presence_stats`, `history`, `history_remove`, `channels`, `info`, `batch` | Same paths, fields and codes |
| `delta`, `label_filter`, `all_users` | `delta` is ignored. The other two get the error `108` |
| `metrics` in `info` | Missing. [Telemetry](../../guides/telemetry/) has the numbers |
| The API with gRPC, the old `/api` with the method in the body, and the key as `?api_key=` | Missing |
| Codes of `disconnect` | From 3000 to 4999. Others get the error `107` |
| Data that is not JSON in answers of `history` and `presence` | The error `108`. Centrifugo answers with the status `500` |
| `subscribe` of a client that is already subscribed | Nothing changes, and the answer is the same |
| `recover_since` of `subscribe` | Also works without `force_recovery`. Centrifugo then ignores it. When the messages are not there any more, the client is unsubscribed with `2500` instead of missing them silently |
| Size of a batch or a `broadcast` | At most 100,000 channels, and 10,000 calls in a batch. When the replies of a batch have reached [the size of a request](../configuration/#limits), the other calls are not made and get the error `106` |
| API keys | Several, each with methods and namespaces of its own. Centrifugo has one key for everything |

## Settings

The options of namespaces have the same names and meanings, except:

| Option | Difference |
| --- | --- |
| `publication_data_format` | The default is `json`. In Centrifugo, a client can publish anything by default, also what clients with JSON cannot receive. `json_object` is missing |
| `history_meta_ttl_initial` | Missing. Before its first message, the position of a channel is known for `history_ttl` |
| `allowed_delta_types`, `delta_publish`, `force_recovery_mode`, `auto_cache_recover`, `allow_tags_filter`, `child`, `shared_position_sync` and the options of maps and polling | Missing |

The rest is configured with variables of its own, which [Configuration](../configuration/) lists.

## Other parts

The web interface, push notifications, consumers of queues and databases, and NATS are missing, and are not planned. Neither are the features of Centrifugo PRO.
