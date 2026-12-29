---
title: Moving from Centrifugo
description: What stays the same, what the settings are called here, and how to switch without lost messages.
order: 9
---

Clients keep the wire protocol, their tokens and the names of their channels. Your backend keeps its requests. Only the configuration has to be written again, because the settings are different ones.

This guide is about the free Centrifugo 6. sous-realtime is an independent project and not affiliated with Centrifugal Labs.

## Check what is missing

[Compatibility](../../reference/compatibility/) lists what is different or missing for [clients](../../reference/compatibility/#clients), [channels](../../reference/compatibility/#channels-and-access), the [server API](../../reference/compatibility/#server-api) and [everything else](../../reference/compatibility/#other-parts). Look for what your app uses, such as unidirectional transports, delta compression, consumers of queues or Redis Cluster. That needs a change in your app, or is a reason to stay.

## Write the configuration

There is no `config.json`. Every setting is an [environment variable](../../reference/configuration/), and some of them hold TOML.

| Centrifugo | sous-realtime |
| --- | --- |
| `http_server.port`, `http_server.address` | `SOUS_REALTIME_LISTEN_ADDR`. The port is `8080` by default, and not `8000` |
| `http_server.tls`, `http_server.internal_port` | None. Put [a proxy](../hosting/#put-a-proxy-in-front-of-it) in front of it that adds TLS and keeps `/api/` inside |
| `http_api.key` | `SOUS_REALTIME_API_KEYS`, with the SHA-256 of [each key](../../reference/configuration/#api-keys). The key itself can stay the same |
| `client.allowed_origins` | `SOUS_REALTIME_ALLOWED_ORIGINS` |
| `client.token.hmac_secret_key`, `hmac_previous_secret_key` | `SOUS_REALTIME_TOKEN_HMAC_SECRET`, `SOUS_REALTIME_TOKEN_HMAC_PREVIOUS_SECRET`, each with at least 32 bytes. Replace a shorter one before you move |
| `client.token.rsa_public_key`, `ecdsa_public_key`, `ed25519_public_key` | `SOUS_REALTIME_TOKEN_PUBLIC_KEY` |
| `client.token.jwks_public_endpoint`, `audience`, `issuer` | `SOUS_REALTIME_TOKEN_JWKS_URL`, `SOUS_REALTIME_TOKEN_AUDIENCE`, `SOUS_REALTIME_TOKEN_ISSUER` |
| `client.subscription_token` | The same variables with `SOUS_REALTIME_SUBSCRIPTION_TOKEN_` |
| `client.allow_anonymous_connect_without_token` | `SOUS_REALTIME_ALLOW_ANONYMOUS` |
| `client.user_id_http_header` | None. Let your backend answer the [question `connect`](../authentication/#ask-your-backend) with this header |
| `client.subscribe_to_user_personal_channel` | `SOUS_REALTIME_PERSONAL_CHANNEL_NAMESPACE` |
| `client.connection_limit`, `user_connection_limit` | `SOUS_REALTIME_MAX_CONNECTIONS`, `SOUS_REALTIME_MAX_CONNECTIONS_PER_USER` |
| `client.connection_rate_limit` | `SOUS_REALTIME_MAX_CONNECTS_IN_PROGRESS`, which limits how many come in at once and not in a second |
| `client.rate_limit` | `SOUS_REALTIME_MAX_COMMANDS_PER_SECOND` and `SOUS_REALTIME_MAX_USER_COMMANDS_PER_SECOND`, which are on by default |
| `client.channel_limit`, `queue_max_size` | `SOUS_REALTIME_MAX_SUBSCRIPTIONS`, `SOUS_REALTIME_MAX_WAITING_BYTES` |
| `client.ping_interval`, `pong_timeout`, `stale_close_delay` | `SOUS_REALTIME_PING_INTERVAL_SECONDS`, `SOUS_REALTIME_PONG_TIMEOUT_SECONDS`, `SOUS_REALTIME_CONNECT_TIMEOUT_SECONDS` |
| `channel.max_length`, `websocket.message_size_limit` | `SOUS_REALTIME_MAX_CHANNEL_NAME_BYTES`, `SOUS_REALTIME_MAX_MESSAGE_BYTES` |
| `http_stream.enabled`, `sse.enabled` | None. Both are always on |
| `channel.without_namespace`, `channel.namespaces` | `SOUS_REALTIME_NAMESPACES`, where the first one is called `default` |
| `client.proxy`, `channel.proxy`, `rpc.proxy` | `SOUS_REALTIME_BACKEND` |
| `engine.type`, `engine.redis.address`, `engine.redis.prefix` | `SOUS_REALTIME_REDIS_URL`, with the user and the password in it, and `SOUS_REALTIME_REDIS_PREFIX` |
| `health` | None. [`/health/live` and `/health/ready`](../../reference/api/#health) are always there, and `/health` is not |
| `log.level`, `node.name` | `SOUS_REALTIME_LOG`, `SOUS_REALTIME_NODE_NAME` |
| `opentelemetry`, `prometheus` | [Telemetry](../telemetry/) with OpenTelemetry. There is no endpoint for Prometheus, but it [can receive OTLP itself](https://prometheus.io/docs/guides/opentelemetry/) |
| `shutdown.timeout` | `SOUS_REALTIME_SHUTDOWN_TIMEOUT_SECONDS` |

### Namespaces

| Centrifugo | sous-realtime |
| --- | --- |
| `allow_subscribe_for_client`, `allow_subscribe_for_anonymous`, `subscribe_proxy_enabled` | `subscribe` |
| `allow_publish_for_client`, `allow_publish_for_anonymous`, `allow_publish_for_subscriber`, `publish_proxy_enabled` | `publish` |
| `allow_history_for_client`, `allow_history_for_anonymous`, `allow_history_for_subscriber` | `read_history` |
| `allow_presence_for_client`, `allow_presence_for_anonymous`, `allow_presence_for_subscriber` | `read_presence` |
| `force_recovery`, `allow_recovery` | `recovery`, which is on with every history |
| `force_positioning`, `allow_positioning` | None. Recovery includes it |
| `join_leave`, `force_push_join_leave` | `join_leave` with `"requested"` or `"always"`, which needs `presence = true` |
| `allow_user_limited_channels` | `user_limited_channels` |
| `sub_refresh_proxy_enabled` | `backend_renews_subscriptions` |
| `channel_regex` | `name_pattern`, which the [whole name](../../reference/configuration/#namespaces) has to match |
| `publication_data_format` | `data_format`, where `json` is the default. In Centrifugo, a client can publish anything by default, also what clients with JSON cannot receive |
| `history_meta_ttl` | `position_ttl` |
| `history_max_publication_limit`, `recovery_max_publication_limit` | `max_history_page`, `max_recovered` |
| `presence`, `history_size`, `history_ttl` | Same |
| All others | Missing |

The first four take one value each. `…_for_client` becomes `"users"`, and `"everyone"` together with `…_for_anonymous`. `…_for_subscriber` becomes `"subscribers"`, and `…_proxy_enabled` becomes `"backend"`.

### Questions to the backend

| Centrifugo | sous-realtime |
| --- | --- |
| `endpoint`, `timeout` | `url`, `timeout` |
| `http_headers`, `emulated_headers`, `http.static_headers` | `forward_headers`, `forward_claimed_headers`, `headers` |
| `include_connection_meta`, `binary_encoding` | `include_meta`, `base64` |
| `http.status_to_code_transforms` | None. [`401` and `403` refuse](../authentication/#when-the-backend-does-not-answer) |
| `proxies` with names of their own | None. Each question goes to one address for all namespaces |

## Look at what behaves differently

- **A history brings recovery with it.** Set `recovery = false` where subscribers must not get earlier messages.
- **`$` does not protect a channel.** `$news` is an ordinary channel in the namespace `default`, and open to all whom `subscribe` lets in there. Give channels that need a token a namespace without `subscribe`, such as `private:news`. `$chat:1` does not work at all, because the name of a namespace cannot have a `$`.
- **Data that is not JSON** needs `data_format = "binary"` in the namespace.
- **Commands are limited.** A client that sends more than 1,000 in a second gets errors.

## Switch

The two servers do not know each other, so a message that is published to one does not reach the clients of the other.

1. Start sous-realtime under another address, with the same secrets for tokens and the same API key.
2. Let your backend publish to both. Until the switch is over, that includes `unsubscribe` and `disconnect`.
3. Move the clients: change the address in your app, or let the proxy send `/connection/` and `/emulation` to sous-realtime. The paths are the same. This only counts for new connections. Those that are open stay with Centrifugo until it or the proxy closes them, and Nginx, for example, keeps open WebSockets when it gets a new configuration.
4. Stop Centrifugo, and then stop publishing to it. The clients that are left come back by themselves, and the proxy sends them to sous-realtime. If you have changed the address in your app instead, first wait until nobody uses an old version of it.

Every client that has moved gets `recovered: false` once for each channel with a history, and loads the state from your backend.

To go back, do the same in the other direction.
