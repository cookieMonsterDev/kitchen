---
title: Configuration
description: Every environment variable, and the fields of namespaces, API keys and the backend.
order: 2
---

Every setting is an environment variable. Each also has a `_FILE` form that names a file holding the value, for example `SOUS_REALTIME_API_KEYS_FILE=/run/secrets/api-keys`. Setting both forms is an error, and an empty value is the same as none.

An invalid configuration stops startup with a list of the problems. Unknown `SOUS_REALTIME_` variables are logged and ignored, so an older version still starts during a rollback.

## Channels and access

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_NAMESPACES` | none | [Namespaces](#namespaces), in TOML. Without them there are no channels |
| `SOUS_REALTIME_PERSONAL_CHANNEL_NAMESPACE` | none | A namespace in which each user gets a [channel of their own](../../guides/channels/#channels-that-the-server-chooses). The options of this namespace must not let others in |
| `SOUS_REALTIME_API_KEYS` | none | [API keys](#api-keys), in TOML. Without them the server API refuses every request |
| `SOUS_REALTIME_BACKEND` | none | [Questions to your backend](#backend), in TOML |
| `SOUS_REALTIME_ALLOW_ANONYMOUS` | `false` | Whether clients may connect without a token |
| `SOUS_REALTIME_ALLOWED_ORIGINS` | none | The [web pages](../../guides/authentication/#origins) from which browsers may connect, with spaces between them. `*` stands for any part of a host, and alone for every page |

## Tokens

[Authentication](../../guides/authentication/#tokens) explains them. Each variable also exists with `SOUS_REALTIME_SUBSCRIPTION_TOKEN_`, for tokens with which clients subscribe. Without any of those, the ones below apply to both.

| Variable | Meaning |
| --- | --- |
| `SOUS_REALTIME_TOKEN_HMAC_SECRET` | The secret for HS256, HS384 and HS512, with at least 32 bytes |
| `SOUS_REALTIME_TOKEN_HMAC_PREVIOUS_SECRET` | An earlier secret, also with at least 32 bytes, whose tokens are still accepted |
| `SOUS_REALTIME_TOKEN_PUBLIC_KEY` | One or more public keys for RSA, ECDSA or Ed25519, in PEM |
| `SOUS_REALTIME_TOKEN_JWKS_URL` | Where an identity provider publishes its keys. It cannot be combined with the other keys |
| `SOUS_REALTIME_TOKEN_AUDIENCE` | What the claim `aud` must contain |
| `SOUS_REALTIME_TOKEN_ISSUER` | What the claim `iss` must be |

## Statuses

[Status](../../guides/status/) explains them.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_STATUSES` | none | Up to 100 names that a status can have, with commas between them, such as `online,away`. [The order counts](../../guides/status/#turn-it-on): the first is that of a user who comes online and the only one that counts as active, and earlier ones win when the connections of a user differ. `offline` is not one of them. Without names there are no statuses |
| `SOUS_REALTIME_STATUS_OFFLINE_DELAY_SECONDS` | `10` | Time for which the status of a connection still counts after it has ended, so that others do not notice a reconnect. Without another connection, the user is `offline` then |
| `SOUS_REALTIME_WATCH_STATUSES` | `nobody` | Who may watch any user without a token: `nobody`, `users`, `everyone`, or `backend` to ask yours with the question `subscribe`. It needs `SOUS_REALTIME_STATUSES` |
| `SOUS_REALTIME_MAX_WATCHED_STATUSES` | `100` | Users that one connection can watch |
| `SOUS_REALTIME_MAX_REMEMBERED_STATUSES` | `250000` | Users of whom the node remembers while they are offline when they were active, and whether they are hidden. When there are more, it forgets those that have been offline for the longest time. With [several nodes](#several-nodes), Redis remembers all of them for 30 days instead, unless it needs the memory, and those who are hidden for as long as it runs |
| `SOUS_REALTIME_STATUS_WEBHOOKS` | `false` | Whether your backend learns through [webhooks](#webhooks) that users come online or go offline |

## Webhooks

[Webhooks](../../guides/webhooks/) explains them. Set both variables, and choose the events with the option `webhooks` of a [namespace](#namespaces) and with `SOUS_REALTIME_STATUS_WEBHOOKS`.

| Variable | Meaning |
| --- | --- |
| `SOUS_REALTIME_WEBHOOK_URL` | Where your backend takes events: an address with `http` or `https` |
| `SOUS_REALTIME_WEBHOOK_SECRETS` | What signs them: `whsec_` and the base64 of 24 to 64 bytes. Several, with spaces between them, sign each request together, so that you can replace one |

## Several nodes

[Hosting](../../guides/hosting/#run-several-nodes) explains how nodes share what they know. Without an address, a node is alone.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_REDIS_URL` | none | The address of the server with Redis or Valkey: `redis://user:password@host:6379`, or `rediss://` with TLS |
| `SOUS_REALTIME_REDIS_PREFIX` | `sous-realtime` | What the names of all keys and topics there begin with. Nodes with the same one belong together |

## Limits

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_MAX_CONNECTIONS` | none | Connections of the node, from their first request on. More get the status `503`. Let your reverse proxy limit how many one address can open, or a single one could use them all |
| `SOUS_REALTIME_MAX_CONNECTIONS_PER_USER` | none | Connections of one user on this node |
| `SOUS_REALTIME_MAX_CONNECTS_IN_PROGRESS` | `256` | Clients that are let in at the same time. Others wait up to 3 seconds for their turn, and are then told to come back later. Clients that the server [subscribes again](../../guides/channels/#channels-that-the-server-chooses) because a history is lost need a turn too, but wait as long as it takes |
| `SOUS_REALTIME_MAX_SUBSCRIPTIONS` | `128` | Channels to which one connection can subscribe |
| `SOUS_REALTIME_MAX_COMMANDS_PER_SECOND` | `1000` | Commands of one connection. More get the error `111`, and a client that goes on is disconnected |
| `SOUS_REALTIME_MAX_USER_COMMANDS_PER_SECOND` | `5000` | Commands of all connections of one user |
| `SOUS_REALTIME_MAX_MESSAGE_BYTES` | `65536` | A message of a client, which can have several commands |
| `SOUS_REALTIME_MAX_CHANNEL_NAME_BYTES` | `255` | The name of a channel, which must be ASCII |
| `SOUS_REALTIME_MAX_WAITING_BYTES` | `1048576` | What may wait for a client that does not read fast enough. Then it is disconnected with the code `3008`, and the SDKs come back. For clients without WebSocket, four times as much may wait. Replies do not count, but the next command waits until the client has read most of them. A reply with messages from the history has at most about this much data too, but at least one message. SDKs give up a reply after 5 seconds, so do not set more than your clients can receive in that time |
| `SOUS_REALTIME_MAX_IDLE_CHANNELS` | `250000` | Channels without subscribers and messages whose position the node remembers. When there are more, it forgets those that were idle for the longest time, and clients that come back there cannot recover. With [several nodes](#several-nodes) there is no limit, because Redis remembers them |
| `SOUS_REALTIME_MAX_API_REQUEST_BYTES` | `33554432` | A request to the server API. When the replies to a batch have reached it, the other calls of the batch are not made. There are [more limits](../api/#requests) |

## Server

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_LISTEN_ADDR` | `0.0.0.0:8080` | Address for clients and the server API. The default is open to the network, and `127.0.0.1:8080` only to programs on the same machine |
| `SOUS_REALTIME_NODE_NAME` | the name of the host | What [`info`](../api/#info) calls this node |
| `SOUS_REALTIME_WORKERS` | the number of CPUs | Threads that serve connections. More than the CPUs that the server may use make it slower, and there can be at most 1024 |
| `SOUS_REALTIME_CONNECT_TIMEOUT_SECONDS` | `10` | Time for a client to send `connect` |
| `SOUS_REALTIME_PING_INTERVAL_SECONDS` | `25` | Time between two pings to a client |
| `SOUS_REALTIME_PONG_TIMEOUT_SECONDS` | `8` | Time for a client to answer a ping. It must be shorter than the interval |
| `SOUS_REALTIME_SHUTDOWN_TIMEOUT_SECONDS` | `30` | Time for all clients to leave after `SIGTERM`. They are sent away evenly over the first half. The node then needs up to 10 seconds more to finish its other work |
| `SOUS_REALTIME_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), such as `info,sous_realtime=debug` |
| `SOUS_REALTIME_OTEL_ENABLED` | `false` | Whether to export [telemetry](../../guides/telemetry/) |
| `SOUS_REALTIME_OTEL_HEADERS` | none | Headers for the collector, such as `authorization=Bearer%20abc` |

## Namespaces

Each namespace is a table such as `[chat]`. [Channels](../../guides/channels/#namespaces) has an example and explains what they do.

The name of a namespace has ASCII letters, digits, `-`, `_` and `.`. Durations look like `10m`, `1h30m` or `500ms`.

| Option | Default | Meaning |
| --- | --- | --- |
| `subscribe` | `nobody` | [Who may](../../guides/channels/#who-may-do-what) subscribe without a token: `nobody`, `users`, `everyone` or `backend` |
| `publish` | `nobody` | Who may publish: `nobody`, `subscribers`, `users`, `everyone` or `backend` |
| `read_history` | `nobody` | Who may read the history: `nobody`, `subscribers`, `users` or `everyone`. It needs `history_size`. Subscribers can also get messages with `recovery` |
| `read_presence` | `nobody` | Who may see who is in a channel, with the same values. It needs `presence` |
| `user_limited_channels` | `false` | Whether the users after a `#` in the name may subscribe, and nobody else |
| `name_pattern` | none | A regular expression for the name after the namespace and its colon. The whole of it must match, so `[0-9]+` allows `chat:17`, but not `chat:admin-1`. This counts when a client subscribes, also with a token, and not for channels that the server chooses |
| `data_format` | `json` | What the data of a message is: `json`, or `binary` for anything. A client that uses JSON is disconnected when it would get data that is not JSON |
| `history_size` | `0` | Messages that a channel keeps |
| `history_ttl` | none | How long it keeps them. `history_size` and `history_ttl` need each other |
| `position_ttl` | `720h` | How long the position of a channel is known after it was last used, at least `history_ttl`. Before its first message, it is only `history_ttl`. With [several nodes](#several-nodes), both are at least an hour |
| `max_history_page` | `300` | The most messages that a client gets with one request for the history. It gets fewer when they are larger than [`SOUS_REALTIME_MAX_WAITING_BYTES`](#limits) |
| `recovery` | `true` | Whether clients that come back get what they missed, if there is a history. [Every subscriber can use it](../../guides/channels/#history-and-recovery) to get earlier messages |
| `max_recovered` | `300` | The most messages that a client can recover. Together, they can also not be larger than [`SOUS_REALTIME_MAX_WAITING_BYTES`](#limits) |
| `presence` | `false` | Whether the server knows who is in a channel |
| `join_leave` | `never` | Which subscribers learn that others come and go: `never` anybody, those that ask for it with `requested`, or `always` all. The last two need `presence = true` |
| `backend_renews_subscriptions` | `false` | Whether your [backend](#backend) decides how long a subscription lasts, instead of new tokens of the client |
| `webhooks` | `false` | Whether your backend learns through [webhooks](#webhooks) that a channel gets its first subscriber or has none any more |
| `empty_delay` | `10s` | How long a channel has no subscribers before your backend learns that, so that a reconnect causes no events |
| `activity` | none | What clients can [say that they are doing](#activity) |

### Activity

Each kind of [activity](../../guides/activity/#turn-it-on) is a table with a name that you choose, such as `[board.activity.cursor]`. All its options have a default:

| Option | Default | Meaning |
| --- | --- | --- |
| `set` | `subscribers` | Which subscribers of the channel may do it: `subscribers` for all, `users` for those with a user, or `nobody` without a token that allows it |
| `lifetime` | `10s` | How long it lasts when the client does not renew it. It must be longer than `min_interval` |
| `min_interval` | `100ms` | Time between two updates with one subscription. One may come early, so that a client can stop and start again at once. Those who follow never get more than one message in 100 milliseconds, however many updates there are |
| `max_data_bytes` | `1024` | The largest `data` of an update. With `0` there is none |
| `max_listed` | `10` | How many of those who do it are named in a message. The others are only counted |

## API keys

Each key has a name, which you choose, and the SHA-256 of the key itself:

```toml
[backend]
secret_sha256 = "…"

[news-job]
secret_sha256 = "…"
methods = ["publish", "broadcast"]
namespaces = ["news"]
```

[Create the secrets](../../guides/hosting/#create-the-secrets) shows how to make both. `methods` limits a key to some [methods](../api/), and `namespaces` to the channels in some namespaces. A key with `namespaces` cannot use `disconnect`, `refresh`, `info`, `status` and `status_update`, which concern more than channels. What a key may not do fails with the error `103`.

## Backend

Which questions [your backend](../../guides/authentication/#ask-your-backend) answers, and where:

```toml
[connect]
url = "https://app.example.com/realtime/connect"
timeout = "2s"
headers = { X-Key = "…" }
forward_headers = ["Cookie"]
```

The tables are `connect`, `refresh`, `subscribe`, `sub_refresh`, `publish` and `rpc`:

| Field | Default | Meaning |
| --- | --- | --- |
| `url` | required | An address with `http` or `https` |
| `timeout` | `1s` | Time for the answer, including the wait for a turn |
| `max_requests_in_progress` | `128` | Questions that the node asks there at the same time. Others wait for their turn |
| `headers` | none | Headers of every question, for example a key by which your backend knows the server |
| `forward_headers` | `[]` | Headers of the client's request that are passed on, but none that belong to the connection, such as `Host` |
| `forward_claimed_headers` | `[]` | Headers that a client sends with `connect`, where it can write anything |
| `include_meta` | `false` | Whether the question has the `meta` of the connection |
| `base64` | `false` | Whether payloads are sent as base64 in `b64data`, so that they need not be JSON |

## Network

A node speaks plain HTTP/1.1 and WebSocket. Put a reverse proxy with TLS in front of it unless the network is private. Clients need `/connection/` and `/emulation`, and only your backend needs `/api/`.

| Path | For |
| --- | --- |
| `/connection/websocket` | Clients with WebSocket |
| `/connection/http_stream`, `/connection/sse`, `/emulation` | Clients without it |
| `/api/` | Your backend |
| `/health/live`, `/health/ready` | Health checks |

A node trusts the certificates of public authorities when it asks your backend, fetches keys, sends webhooks or telemetry, or connects to Redis with TLS. To let it trust a private authority, mount a file with its certificate in PEM and name it in the variable `SSL_CERT_FILE`. The public authorities then no longer count, unless the file has them too.
