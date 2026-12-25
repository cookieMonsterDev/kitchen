---
title: Configuration
description: Every environment variable, and the fields of namespaces and API keys.
order: 1
---

Every setting is an environment variable. Each also has a `_FILE` form that names a file holding the value, for example `SOUS_REALTIME_API_KEYS_FILE=/run/secrets/api-keys`. Setting both forms is an error.

An invalid configuration stops startup with a list of the problems. Unknown `SOUS_REALTIME_` variables are logged and ignored, so an older version still starts during a rollback.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_REALTIME_NAMESPACES` | none | [Namespaces](#namespaces), in TOML. Without them there are no channels |
| `SOUS_REALTIME_API_KEYS` | none | [API keys](#api-keys), in TOML. Without them the server API refuses every request |
| `SOUS_REALTIME_ALLOW_ANONYMOUS` | `false` | Whether clients may connect without a token |
| `SOUS_REALTIME_LISTEN_ADDR` | `0.0.0.0:8080` | Address for clients and the server API |
| `SOUS_REALTIME_WORKERS` | the number of CPUs | Threads that serve connections. More than the CPUs that the server may use make it slower |
| `SOUS_REALTIME_CONNECT_TIMEOUT_SECONDS` | `10` | Time for a client to send `connect` |
| `SOUS_REALTIME_PING_INTERVAL_SECONDS` | `25` | Time between two pings to a client |
| `SOUS_REALTIME_PONG_TIMEOUT_SECONDS` | `8` | Time for a client to answer a ping. It must be shorter than the interval |
| `SOUS_REALTIME_SHUTDOWN_TIMEOUT_SECONDS` | `30` | How long to wait for clients to leave after `SIGTERM` |
| `SOUS_REALTIME_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), such as `info,sous_realtime=debug` |

## Namespaces

The name of a channel starts with its namespace and a colon, such as `chat:room-1`. A channel without a colon is in the namespace `default`. Channels of a namespace that is not configured do not exist.

```toml
[default]
allow_subscribe_for_client = true
allow_subscribe_for_anonymous = true

[chat]
allow_subscribe_for_client = true
allow_publish_for_client = true
```

The options have the names of those in Centrifugo:

| Option | Default | Meaning |
| --- | --- | --- |
| `allow_subscribe_for_client` | `false` | Whether clients may subscribe |
| `allow_subscribe_for_anonymous` | `false` | Whether that includes clients without a token |
| `allow_publish_for_client` | `false` | Whether clients may publish |
| `allow_publish_for_anonymous` | `false` | Whether that includes clients without a token |
| `publication_data_format` | `json` | What the data of a publication is: `json`, or `binary` for anything. A client that uses JSON is disconnected when it would get data that is not JSON |

## API keys

Each key has a name, which you choose, and the SHA-256 of the key itself:

```toml
[backend]
secret_sha256 = "…"
```

Make a key and its SHA-256 with:

```sh
key=$(openssl rand -hex 32)
printf %s "$key" | openssl dgst -sha256 -r | cut -d' ' -f1
```

## Limits

- The name of a channel has at most 255 bytes.
- A connection can subscribe to 128 channels.
- A message of a client has at most 64 KiB, and a request to the server API at most 2 MB.
- When more than 1 MiB waits for a client that does not read fast enough, the client is disconnected with the code `3008`. Client SDKs then connect again.

## Network

A node speaks plain HTTP/1.1 and WebSocket. Put a reverse proxy with TLS in front of it unless the network is private. `GET /health/live` and `GET /health/ready` answer with `200` while the node runs.
