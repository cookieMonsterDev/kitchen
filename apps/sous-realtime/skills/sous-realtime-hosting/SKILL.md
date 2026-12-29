---
name: sous-realtime-hosting
description: >
  Use when running sous-realtime: the Docker image, the program with systemd, environment variables
  and secret files, a reverse proxy such as Caddy or Nginx for WebSocket, limits of connections and memory, several nodes with
  Redis or Valkey, what happens when Redis or a node fails, webhooks and their signatures, telemetry
  with OpenTelemetry, upgrades, a node that does not start or is not ready, or moving from Centrifugo.
metadata:
  purpose: >-
    Takes a project from nothing to a running, secured sous-realtime behind a proxy, and keeps it
    running: several nodes, limits, webhooks, monitoring and upgrades.
  type: lifecycle
  library: 'sous-realtime'
  library_version: '1.0.0'
requires:
  - sous-realtime
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-realtime/README.md'
  - 'cookieMonsterDev/kitchen:apps/sous-realtime/Dockerfile'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/hosting.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/webhooks.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/telemetry.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/moving-from-centrifugo.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/configuration.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/performance.md'
---

# sous-realtime hosting

This skill builds on `sous-realtime`. Read it first for the rules every task shares.

## Setup

Follow the [hosting guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/): take the image of a release or build
it, create the files with the secrets, start it with Docker Compose, and put a proxy in front of it.
Without Docker, use the program of a release and the
[systemd service](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/#run-it-without-docker) of the guide. Keep to this:

- Each secret is in a file that is not committed, named in a `_FILE` variable.
- `api-keys.toml` has only the SHA-256 of an API key. The key itself goes to the backend.
- The port is bound to `127.0.0.1`, or reachable only in a private network.
- The proxy passes on `/connection/` and `/emulation`, and nothing else. `/api/` is for the backend.
- `stop_grace_period` is `45s`, or `TimeoutStopSec` with systemd.
- With Docker, the secret files stay readable, and their folder keeps other users out, because the
  image runs as user `65532`.
- `SOUS_REALTIME_ALLOWED_ORIGINS` names the pages of the app, and not `*`.

## Core Patterns

### Set the limits

- `SOUS_REALTIME_MAX_CONNECTIONS` protects the memory of the machine.
  [Performance](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/performance/) has the memory of a connection.
- `SOUS_REALTIME_MAX_CONNECTIONS_PER_USER` keeps one user from taking them all. Let the proxy limit
  the connections of one address.
- The container needs as many open files as it has connections. Look at `ulimits` of Docker.
- On Linux, one proxy can open only about 28,000 connections to one address of a node, unless
  `net.ipv4.ip_local_port_range` is larger.

### Run several nodes

Start with one. Add nodes when one is too small, or when an upgrade must not lose the histories.

1. Start one Redis (7 or newer) or Valkey (8 or newer) in a private network, with `maxmemory` and
   `maxmemory-policy volatile-lru`. Never use an `allkeys` policy. Give the nodes a user with a
   password and turn off the user `default`, with the two lines of the
   [hosting guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/#run-several-nodes).
   It needs no persistence. Cluster and Sentinel are not supported.
2. Give every node the same configuration, and `SOUS_REALTIME_REDIS_URL_FILE`.
3. Put a load balancer in front of them with `/health/ready` as the health check. It needs no sticky
   sessions.

Two environments on one Redis need different values of `SOUS_REALTIME_REDIS_PREFIX`. The number of the
database does not separate them.

### Receive webhooks

They tell the backend when a channel gets its first subscriber or has none any more, and when users
come online or go offline. Turn them on for a namespace with `webhooks = true`, and for users with
`SOUS_REALTIME_STATUS_WEBHOOKS=true`. Copy the function from the
[webhooks guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/webhooks/#verify), which verifies the signature.

- An event tells what is true now, not everything that has happened. Store the state, and count
  nothing with it.
- It can come twice. Of two about the same channel or user, the later `timestamp` counts.
- Answer within 15 seconds, and do slow work afterwards.

### Watch it

- `GET /health/live` answers while the process runs, `GET /health/ready` while it can do everything.
  It answers `503` while Redis is gone, and clients stay connected.
- JSON logs go to standard output. With `SOUS_REALTIME_OTEL_ENABLED=true`, traces, metrics and logs go to
  a collector that accepts OTLP over HTTP. Give each node its own `service.instance.id`.
- Alert on `sous_realtime.redis.up` with `0`, on `sous_realtime.webhook.events` with `failed`, on
  `sous_realtime.node.congested`, and on many `sous_realtime.recoveries` with `not_recovered`.

### Move from Centrifugo

Clients keep the wire protocol, tokens and channel names. The configuration has to be written again. Follow
[the guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/moving-from-centrifugo/), which has the old and the new names side
by side, and look first for what is missing. A `$` does not protect a channel here: give private channels
a namespace without `subscribe`.

## Common Mistakes

- **CRITICAL — Serving port 8080 to the internet.** Tokens and API keys cross it in plain text, and
  everybody can try API keys.
- **CRITICAL — A Redis that others can reach without a password.** They can read all messages, send
  their own and control every connection. Use `rediss://` where the network is not trusted.
- **HIGH — A proxy that buffers or closes quiet connections.** Messages come late, or clients
  reconnect all the time. A quiet connection has a ping every 25 seconds.
- **HIGH — `SOUS_REALTIME_ALLOWED_ORIGINS="*"` together with cookies.** Any page can then connect as the
  user who visits it.
- **HIGH — More `SOUS_REALTIME_WORKERS` than CPUs.** It makes the server slower.
- **MEDIUM — Docker's default of 10 seconds to stop.** Clients are then cut off all at once.
- **MEDIUM — An `--env-file` with TOML in it.** It cannot hold several lines. Use the `_FILE`
  variables.

## Completion

- `/health/ready` answers `200`, and the log has no warning about unknown variables or Redis.
- A client connects through the proxy with WebSocket, and gets a message at once.
- `/api/` does not answer from the internet.
- After `docker compose restart`, the client comes back by itself.

## References

- [Configuration](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/configuration/): every variable, namespace option and API key field.
- [Hosting](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/), [webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/webhooks/) and [telemetry](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/telemetry/).
