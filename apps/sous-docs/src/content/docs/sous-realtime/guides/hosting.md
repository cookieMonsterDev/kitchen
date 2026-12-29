---
title: Hosting
description: Run sous-realtime on a server with or without Docker, put a proxy in front of it, and share the work between several nodes.
order: 7
---

sous-realtime is one program, which runs from its Docker image or [without Docker](#run-it-without-docker). A single node keeps everything in its memory and needs nothing else. [Several nodes](#run-several-nodes) share what they know through Redis or Valkey.

## Get the image

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) has an image for `amd64` and `arm64`:

```sh
docker pull ghcr.io/cookiemonsterdev/sous-realtime:1.0.0
```

Name a version, so that an [upgrade](#upgrade) happens only when you want it. The tag `latest` is the newest release. To build the image yourself, run this in the root of the [repository](https://github.com/cookieMonsterDev/kitchen), and use the name `sous-realtime` in the file below:

```sh
docker build -f apps/sous-realtime/Dockerfile -t sous-realtime .
```

## Create the secrets

```sh
mkdir -p secrets && chmod 700 secrets && echo '*' > secrets/.gitignore
openssl rand -hex 32 | tr -d '\n' > secrets/token-secret
openssl rand -hex 32 | tr -d '\n' > secrets/api-key
openssl dgst -sha256 -r < secrets/api-key | cut -d' ' -f1
```

Your backend needs the first two: `token-secret` to sign the [tokens](../authentication/#tokens) of clients, and `api-key` for the [server API](../../reference/api/). The last command prints the hash of the key, which is all that sous-realtime needs to know:

```toml
# secrets/api-keys.toml
[backend]
secret_sha256 = "<64 hexadecimal digits>"
```

## Start it

```yaml
# compose.yaml
services:
  sous-realtime:
    image: ghcr.io/cookiemonsterdev/sous-realtime:1.0.0
    restart: unless-stopped
    ports: ["127.0.0.1:8080:8080"]
    stop_grace_period: 45s
    environment:
      SOUS_REALTIME_ALLOWED_ORIGINS: https://app.example.com
      SOUS_REALTIME_TOKEN_HMAC_SECRET_FILE: /run/secrets/token-secret
      SOUS_REALTIME_API_KEYS_FILE: /run/secrets/api-keys
      SOUS_REALTIME_NAMESPACES: |
        # Clients need a token for each channel, because `subscribe` is missing.
        [chat]
        history_size = 100
        history_ttl = "10m"
    secrets: [token-secret, api-keys]
secrets:
  token-secret: { file: secrets/token-secret }
  api-keys: { file: secrets/api-keys.toml }
```

- **Leave the secret files readable.** Compose mounts them with their own permissions, and the image runs as the user `65532`. The folder keeps other users out.
- **Give it time to stop.** On `SIGTERM`, a node takes no new clients and sends the others away one after the other, so that they do not all come back at once. That takes up to [`SOUS_REALTIME_SHUTDOWN_TIMEOUT_SECONDS`](../../reference/configuration/#server), and up to 10 seconds more to send the last webhooks and telemetry.
- **Set a limit for connections** with [`SOUS_REALTIME_MAX_CONNECTIONS`](../../reference/configuration/#limits) that fits the memory of the machine. [Performance](../../reference/performance/) says how much a connection needs. Each one is also an open file: the node raises its own limit to what the system allows, which `ulimits` in the Compose file can change.

`GET /health/live` answers while the process runs, and `GET /health/ready` with `200` while the node can do everything. The image has a health check. [Telemetry](../telemetry/) covers logs, traces and metrics.

## Run it without Docker

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) also has the program for Linux and macOS, on `amd64` and `arm64`. This downloads the one for Linux on `amd64`, checks and installs it:

```sh
version=1.0.0
archive="sous-realtime_${version}_linux_amd64.tar.gz"
release="https://github.com/cookieMonsterDev/kitchen/releases/download/sous-realtime-v${version}"
curl -fLO "$release/$archive" -O "$release/sous-realtime_${version}_checksums.txt"
sha256sum --check --ignore-missing "sous-realtime_${version}_checksums.txt" &&
  tar -xzf "$archive" sous-realtime &&
  sudo install sous-realtime /usr/local/bin/
```

With the [GitHub CLI](https://cli.github.com), `gh attestation verify "$archive" --repo cookieMonsterDev/kitchen` also proves that this repository built it.

- **Linux needs glibc 2.39 or later,** as in Debian 13 and Ubuntu 24.04. Use the image on older ones and on Alpine.
- **It uses the certificate authorities of the system** for everything that it reaches with TLS, such as your backend. On Debian and Ubuntu they are in the package `ca-certificates`.

Put `token-secret` and `api-keys.toml` from [above](#create-the-secrets) into `/etc/sous-realtime`, readable only by root, and your [namespaces](../../reference/configuration/#namespaces) into `namespaces.toml` next to them. With systemd, this service passes them on. It stores nothing on the disk:

```ini
# /etc/systemd/system/sous-realtime.service
[Unit]
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/sous-realtime
DynamicUser=yes
LoadCredential=token-secret:/etc/sous-realtime/token-secret
LoadCredential=api-keys:/etc/sous-realtime/api-keys.toml
LoadCredential=namespaces:/etc/sous-realtime/namespaces.toml
Environment=SOUS_REALTIME_LISTEN_ADDR=127.0.0.1:8080
Environment=SOUS_REALTIME_ALLOWED_ORIGINS=https://app.example.com
Environment=SOUS_REALTIME_TOKEN_HMAC_SECRET_FILE=%d/token-secret
Environment=SOUS_REALTIME_API_KEYS_FILE=%d/api-keys
Environment=SOUS_REALTIME_NAMESPACES_FILE=%d/namespaces
Restart=always
TimeoutStopSec=45
LimitNOFILE=524288

[Install]
WantedBy=multi-user.target
```

Start it with `sudo systemctl enable --now sous-realtime`. The proxy, the time to stop and the limit for connections are as important as with Docker.

## Put a proxy in front of it

A node speaks plain HTTP. A reverse proxy adds TLS, and keeps `/api/` away from the internet. With [Caddy](https://caddyserver.com), this is all:

```text
realtime.example.com {
	@others not path /connection/* /emulation
	respond @others 404
	reverse_proxy 127.0.0.1:8080
}
```

If Caddy runs in the same Compose network, the address is `sous-realtime:8080` instead.

Clients then use `wss://realtime.example.com/connection/websocket`. Your backend does not go through the proxy: on the same machine, it calls the [server API](../../reference/api/) at `http://127.0.0.1:8080/api/`. If it is on another machine, let the node listen on an address in a private network, and never on a public one.

With another proxy, make sure that it:

- passes on `Upgrade` and `Connection`, which WebSocket needs and [Nginx only does when told](https://nginx.org/en/docs/http/websocket.html), and the `Origin` that the browser sent
- does not buffer responses, or clients without WebSocket get their messages late. Nginx does what the node says about that by itself
- keeps a connection open for longer than [the time between two pings](../../reference/configuration/#server), 25 seconds by default, when nothing else is sent
- limits how many connections one address can open

On Linux, a proxy can open about 28,000 connections to one address of a node, unless you raise `net.ipv4.ip_local_port_range`.

## Run several nodes

Several nodes serve more clients than one, and take over from each other. They find each other through a server with Redis 7 or Valkey 8, or a newer version. Give all of them the same configuration. Write the address of that server into `secrets/redis-url`:

```text
redis://sous-realtime:<password>@redis.example.com:6379
```

Then add it to the Compose file of each node:

```yaml
services:
  sous-realtime:
    environment:
      SOUS_REALTIME_REDIS_URL_FILE: /run/secrets/redis-url
    secrets: [token-secret, api-keys, redis-url]
secrets:
  redis-url: { file: secrets/redis-url }
```

Encode special characters of the password, such as `%23` for `#`. With `rediss://` the connection is encrypted, and the server has to prove its name.

Then put a load balancer in front of the nodes, with `/health/ready` as its health check. Any node can serve any client and any request of your backend, so it needs no sticky sessions, also not for clients without WebSocket. Connections last long, so let it choose the node with the fewest connections if it can.

What the server with Redis or Valkey needs:

- **Protection.** Whoever reaches it can read all messages, send their own, and control every connection. So keep it in a private network, and use `rediss://` if you do not trust that. Also give the nodes a user with a password, and turn off the built-in user `default`, which needs none. If other apps use the server too, each needs a user of its own then. Put these lines into its configuration file, because Redis forgets what was set with `ACL SETUSER` when it restarts. With another prefix, change all three patterns:

  ```text
  user default off
  user sous-realtime on ><password> ~sous-realtime ~sous-realtime:* &sous-realtime:* +@hash +@set +@sortedset +@stream +@string +@connection +@pubsub +evalsha +script|load +exists +del +unlink +expire +pexpire +persist +time +info
  ```

- **One primary.** Redis Cluster and Sentinel are not supported. A managed service that keeps one address and moves it to another server works.
- **No persistence.** What it holds is only of use while the nodes run. When it starts again, histories begin anew, and clients learn that they have to reload. It then also no longer knows which users are [hidden](../status/#hide-somebody), except those who are connected.
- **Enough memory.** It holds the histories. Set `maxmemory`, together with `maxmemory-policy volatile-lru`. When the memory is full, Redis then removes what nobody has used for long: histories, whose clients learn that they cannot recover, [idempotency keys](../../reference/api/#publish), without which a repeated request publishes twice, and when users who are offline were last active. Do not use a policy that begins with `allkeys`, because it also removes who is there. See also [what happens when nothing can be removed](#when-something-fails).
- **To be close to the nodes**, because every message passes it once. A node that gets no answer for 3 seconds counts it as failed.

Two apps can share a server when each has another [`SOUS_REALTIME_REDIS_PREFIX`](../../reference/configuration/#several-nodes). Another number of a database is not enough, because Redis sends messages to the listeners of all databases.

Also:

- **Limits per node add up.** Those of [connections and commands](../../reference/configuration/#limits) apply to each node. A user with connections to all of them can publish that much more, and a flood of messages in one channel also delays the other channels on the nodes that get it.
- **What others do shows a moment later.** The answers of the server API about presence, activity and status, and those to clients, can miss what has happened on another node within the last fraction of a second. [`info`](../../reference/api/#info) can be 3 seconds old.
- **Give each node its own `service.instance.id`** if you use [telemetry](../telemetry/).

## When something fails

| What happens | What clients notice |
| --- | --- |
| A node stops or crashes | They connect to another one, and recover what they have missed |
| A node crashes | For about 20 seconds, others still see its clients in the presence, what they were doing, and the users with their last status |
| Redis is gone | They stay connected, but get no messages from other nodes. To publish, to subscribe, and to read the history or the presence fails with the error `100`, after which clients try again. Statuses stay as they are, and the activity of clients on other nodes ends after 15 seconds |
| Redis is back | In channels with recovery, they get what they have missed, or learn that they could not. In all others, and where they learn who comes and goes, they are subscribed again within 10 seconds, because something may be missing. They stay connected for that, also in [channels that the server chose](../channels/#channels-that-the-server-chooses). Presence can show a client twice for a moment. Users who seem to have gone offline in the meantime stay online for others for another 10 seconds, until that is certain |
| One node was without Redis for more than 15 seconds | If your backend has used a method such as `disconnect` or `unsubscribe` meanwhile, the node cannot know for whom. So its clients connect again within 10 seconds after it is back, with the code `3010`, and what they may do is checked again |
| Redis is full, and can remove nothing | To publish to channels with a history, or with an idempotency key, fails with the error `100`, and so can the first subscription to a channel on a node. Everything else goes on. But if a node loses its connection now, Redis 8.12 lets it come back only when there is memory again. Valkey does not have this problem |

While Redis is gone, `/health/ready` answers `503`, and `sous_realtime.redis.up` is `0`. The nodes connect again by themselves.

Methods of the server API that need every node, such as `disconnect` and `channels`, fail with the error `100` when one of them may not have heard it, or was too busy to answer within 2 seconds. An order such as `disconnect` may have been carried out all the same. After the crash of a node, they fail for up to 20 seconds, and after a restart of Redis for 10 seconds, until all nodes are back. Repeat them until they work, above all when you take away the access of a user. Only if Redis loses its data while a node is still away can such a call be lost after it has worked.

[What is guaranteed](../channels/#history-and-recovery) is the same with one node and with several.

## Upgrade

Change the version in the Compose file, or build your image again, and run `docker compose up --detach`. Without Docker, install the new program and restart the service.

With several nodes, replace one after the other, each with its time to stop. Clients go to the others and recover. The notes of a release say when its nodes cannot share a Redis with those of the version before. Then give the new ones another `SOUS_REALTIME_REDIS_PREFIX`.

With a single node, clients come back to the new one after some seconds. Histories, presence and statuses begin anew, and clients with a history learn that they have to reload.

A variable that an older version does not know is only logged, so a rollback starts too.

## Rotate secrets

- **Tokens with HMAC:** put the new secret into `SOUS_REALTIME_TOKEN_HMAC_SECRET` and the old one into `SOUS_REALTIME_TOKEN_HMAC_PREVIOUS_SECRET`, restart every node, and let your backend sign with the new one. Remove the old one when all tokens with it have expired.
- **API key:** add a second [key](../../reference/configuration/#api-keys), restart every node, switch your backend, and remove the first one.
- **Webhooks:** see [Rotate the secret](../webhooks/#rotate-the-secret).
