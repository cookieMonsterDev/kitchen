---
title: Configuration
description: Every environment variable, and the fields of namespaces, API keys and the backend.
order: 2
---

Every setting is an environment variable. Each also has a `_FILE` form that names a file holding the value, for example `SOUS_REALTIME_API_KEYS_FILE=/run/secrets/api-keys`. Setting both forms is an error.

An invalid configuration stops startup with a list of the problems. Unknown `SOUS_REALTIME_` variables are logged and ignored, so an older version still starts during a rollback.

## Channels and access

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_NAMESPACES` | none | [Namespaces](#namespaces), in TOML. Without them there are no channels |
| `SOUS_REALTIME_PERSONAL_CHANNEL_NAMESPACE` | none | A namespace in which each user gets a [channel of their own](../../guides/channels/#channels-that-the-server-chooses). Its other settings must not let every client subscribe, or read the history or the presence. The options that end with `_for_subscriber` are for that |
| `SOUS_REALTIME_API_KEYS` | none | [API keys](#api-keys), in TOML. Without them the server API refuses every request |
| `SOUS_REALTIME_BACKEND` | none | [Questions to your backend](#backend), in TOML |
| `SOUS_REALTIME_ALLOW_ANONYMOUS` | `false` | Whether clients may connect without a token |
| `SOUS_REALTIME_ALLOWED_ORIGINS` | none | The [web pages](../../guides/authentication/#origins) from which browsers may connect, with spaces between them. `*` stands for any part of a host, and alone for every page |

## Tokens

[Authentication](../../guides/authentication/#tokens) explains them. Each variable also exists with `SOUS_REALTIME_SUBSCRIPTION_TOKEN_`, for tokens with which clients subscribe. Without any of those, the ones below apply to both.

| Variable | Meaning |
| --- | --- |
| `SOUS_REALTIME_TOKEN_HMAC_SECRET` | The secret for HS256, HS384 and HS512, with at least 32 bytes |
| `SOUS_REALTIME_TOKEN_HMAC_PREVIOUS_SECRET` | An earlier secret, whose tokens are still accepted |
| `SOUS_REALTIME_TOKEN_PUBLIC_KEY` | One or more public keys for RSA, ECDSA or Ed25519, in PEM |
| `SOUS_REALTIME_TOKEN_JWKS_URL` | Where an identity provider publishes its keys. It cannot be combined with the other keys |
| `SOUS_REALTIME_TOKEN_AUDIENCE` | What the claim `aud` must contain |
| `SOUS_REALTIME_TOKEN_ISSUER` | What the claim `iss` must be |

## Limits

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_MAX_CONNECTIONS` | none | Connections of the node, from their first request on. More get the status `503`. Let your reverse proxy limit how many one address can open, or a single one could use them all |
| `SOUS_REALTIME_MAX_CONNECTIONS_PER_USER` | none | Connections of one user on this node |
| `SOUS_REALTIME_MAX_CONNECTS_IN_PROGRESS` | `256` | Clients that are let in at the same time. Others wait up to 3 seconds for their turn, and are then told to come back later |
| `SOUS_REALTIME_MAX_SUBSCRIPTIONS` | `128` | Channels to which one connection can subscribe |
| `SOUS_REALTIME_MAX_COMMANDS_PER_SECOND` | `1000` | Commands of one connection. More get the error `111`, and a client that goes on is disconnected |
| `SOUS_REALTIME_MAX_USER_COMMANDS_PER_SECOND` | `5000` | Commands of all connections of one user |
| `SOUS_REALTIME_MAX_MESSAGE_BYTES` | `65536` | A message of a client, which can have several commands |
| `SOUS_REALTIME_MAX_CHANNEL_NAME_BYTES` | `255` | The name of a channel, which must be ASCII |
| `SOUS_REALTIME_MAX_WAITING_BYTES` | `1048576` | What may wait for a client that does not read fast enough. Then it is disconnected with the code `3008`, and the SDKs come back. For clients without WebSocket, four times as much may wait. A reply with messages from the history has at most about this much data too, but at least one message |
| `SOUS_REALTIME_MAX_IDLE_CHANNELS` | `250000` | Channels without subscribers and messages whose position the node remembers. When there are more, it forgets those that were idle for the longest time, and clients that come back there cannot recover |
| `SOUS_REALTIME_MAX_API_REQUEST_BYTES` | `33554432` | A request to the server API. When the replies to a batch have reached it, the other calls of the batch are not made. A request can also have at most 10,000 calls and 100,000 channels |

## Server

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_LISTEN_ADDR` | `0.0.0.0:8080` | Address for clients and the server API |
| `SOUS_REALTIME_NODE_NAME` | the name of the host | What [`info`](../api/#info) calls this node |
| `SOUS_REALTIME_WORKERS` | the number of CPUs | Threads that serve connections. More than the CPUs that the server may use make it slower |
| `SOUS_REALTIME_CONNECT_TIMEOUT_SECONDS` | `10` | Time for a client to send `connect` |
| `SOUS_REALTIME_PING_INTERVAL_SECONDS` | `25` | Time between two pings to a client |
| `SOUS_REALTIME_PONG_TIMEOUT_SECONDS` | `8` | Time for a client to answer a ping. It must be shorter than the interval |
| `SOUS_REALTIME_SHUTDOWN_TIMEOUT_SECONDS` | `30` | Time for all clients to leave after `SIGTERM`. They are sent away evenly over the first half |
| `SOUS_REALTIME_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), such as `info,sous_realtime=debug` |
| `SOUS_REALTIME_OTEL_ENABLED` | `false` | Whether to export [telemetry](../../guides/telemetry/) |
| `SOUS_REALTIME_OTEL_HEADERS` | none | Headers for the collector, such as `authorization=Bearer%20abc` |

## Namespaces

[Channels](../../guides/channels/) explains what they do. The options have the names of those in Centrifugo:

```toml
[default]
allow_subscribe_for_client = true

[chat]
allow_subscribe_for_client = true
allow_publish_for_subscriber = true
presence = true
history_size = 100
history_ttl = "10m"
force_recovery = true
```

The name of a namespace has ASCII letters, digits, `-`, `_` and `.`. Durations look like `10m`, `1h30m` or `500ms`.

| Option | Default | Meaning |
| --- | --- | --- |
| `allow_subscribe_for_client` | `false` | Whether every user may subscribe |
| `allow_subscribe_for_anonymous` | `false` | Whether that includes clients without a user |
| `allow_user_limited_channels` | `false` | Whether the users after a `#` in the name may subscribe |
| `channel_regex` | none | What the name must look like after the namespace, when a client subscribes |
| `allow_publish_for_client`, `allow_publish_for_subscriber` | `false` | Whether every user, or everyone who is subscribed, may publish |
| `allow_publish_for_anonymous` | `false` | Whether that includes clients without a user |
| `publication_data_format` | `json` | What the data of a message is: `json`, or `binary` for anything. A client that uses JSON is disconnected when it would get data that is not JSON |
| `history_size` | `0` | Messages that a channel keeps |
| `history_ttl` | none | How long it keeps them. `history_size` and `history_ttl` need each other |
| `history_meta_ttl` | `720h` | How long the position of a channel is known after it was last used. Before its first message, it is only `history_ttl` |
| `history_max_publication_limit` | `300` | The most messages that a client gets with one request for the history. It gets fewer when they are larger than [`SOUS_REALTIME_MAX_WAITING_BYTES`](#limits) |
| `allow_history_for_client`, `allow_history_for_subscriber` | `false` | Whether every user, or everyone who is subscribed, may read the history |
| `allow_history_for_anonymous` | `false` | Whether that includes clients without a user |
| `force_recovery` | `false` | Whether clients recover missed messages. All official SDKs then do |
| `allow_recovery` | `false` | Whether only those clients do that ask for it. A client that may read the history can always ask |
| `recovery_max_publication_limit` | `300` | The most messages that a client can recover. Together, they can also not be larger than [`SOUS_REALTIME_MAX_WAITING_BYTES`](#limits) |
| `force_positioning`, `allow_positioning` | `false` | Whether a client is told when it missed a message, without getting it. Recovery includes this, and a client that may read the history can always ask for it |
| `presence` | `false` | Whether the server knows who is in a channel |
| `allow_presence_for_client`, `allow_presence_for_subscriber` | `false` | Whether every user, or everyone who is subscribed, may see that |
| `allow_presence_for_anonymous` | `false` | Whether that includes clients without a user |
| `join_leave` | `false` | Whether subscribers can learn when somebody comes or goes |
| `force_push_join_leave` | `false` | Whether they learn it without asking |
| `subscribe_proxy_enabled` | `false` | Whether your [backend](#backend) decides who may subscribe |
| `publish_proxy_enabled` | `false` | Whether it decides about every message of a client |
| `sub_refresh_proxy_enabled` | `false` | Whether it decides how long a subscription lasts |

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

Make a key and its SHA-256 with:

```sh
key=$(openssl rand -hex 32)
printf %s "$key" | openssl dgst -sha256 -r | cut -d' ' -f1
```

`methods` limits a key to some [methods](../api/), and `namespaces` to the channels in some namespaces. A key with `namespaces` cannot use `disconnect`, `refresh` and `info`, which concern more than channels. What a key may not do fails with the error `103`.

## Backend

Which questions [your backend](../../guides/authentication/#ask-your-backend) answers, and where:

```toml
[connect]
endpoint = "https://app.example.com/realtime/connect"
timeout = "2s"
http_headers = ["Cookie"]

[connect.http]
static_headers = { X-Key = "…" }
status_to_code_transforms = [
  { status_code = 401, to_disconnect = { code = 4501, reason = "unauthorized" } },
]
```

The tables are `connect`, `refresh`, `subscribe`, `sub_refresh`, `publish` and `rpc`:

| Field | Default | Meaning |
| --- | --- | --- |
| `endpoint` | required | An address with `http` or `https` |
| `timeout` | `1s` | Time for the answer, including the wait for a turn |
| `max_requests_in_progress` | `128` | Questions that the node asks there at the same time. Others wait for their turn |
| `http_headers` | `[]` | Headers of the client's request that are passed on |
| `emulated_headers` | `[]` | Headers that a client sends with `connect`, where it can write anything |
| `include_connection_meta` | `false` | Whether the question has the `meta` of the connection |
| `binary_encoding` | `false` | Whether payloads are sent as base64 in `b64data`, so that they need not be JSON |
| `http.static_headers` | none | More headers, for example a key by which your backend knows the server |
| `http.status_to_code_transforms` | none | What a status other than `200` means for the client: `to_error` or `to_disconnect` |

## Network

A node speaks plain HTTP/1.1 and WebSocket. Put a reverse proxy with TLS in front of it unless the network is private. Clients need `/connection/` and `/emulation`, and only your backend needs `/api/`.

| Path | For |
| --- | --- |
| `/connection/websocket` | Clients with WebSocket |
| `/connection/http_stream`, `/connection/sse`, `/emulation` | Clients without it |
| `/api/` | Your backend |
| `/health/live`, `/health/ready` | Health checks |
