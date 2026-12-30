---
title: Hosting
description: Run sous-push with or without Docker, on one server or several, back it up, upgrade it, and know what happens when something fails.
order: 5
---

sous-push is one program with a database. The database is a SQLite file for one node, or [PostgreSQL](#run-several-nodes) for several. It needs no other service. [Performance](../../reference/performance/) shows what one node with 2 CPUs can do, with each database.

It must reach Apple, Google and the push services of browsers over the internet. They never connect to it. Only your backend does, and your apps if they [register devices themselves](../../reference/api/#register-a-device-from-the-app).

## Get the image

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) has an image for `amd64` and `arm64`:

```sh
docker pull ghcr.io/cookiemonsterdev/sous-push:1.0.0
```

Name a version, so that an [upgrade](#upgrade) happens only when you want it. The tag `latest` is the newest release. To build the image yourself, run this in the root of the [repository](https://github.com/cookieMonsterDev/kitchen), and use the name `sous-push` in the files below:

```sh
docker build -f apps/sous-push/Dockerfile -t sous-push .
```

The image has the program and the certificates of public authorities, but no shell. It runs as the user `65532`.

## Create the secrets

```sh
mkdir -p secrets && chmod 700 secrets && echo '*' > secrets/.gitignore
echo "whsec_$(openssl rand -base64 32)" > secrets/webhook
openssl rand -hex 32 | tr -d '\n' > secrets/api-key
openssl dgst -sha256 -r < secrets/api-key | cut -d' ' -f1
```

`secrets/api-key` is for your backend. The last command prints its hash, which is all that sous-push needs to know.

Get the keys of the providers that you use, and put them into the same folder. Their pages show where they come from: [Apple](../../providers/apns/), [Firebase](../../providers/fcm/) and [Web Push](../../providers/web-push/).

Then write three files from the [complete example](../../reference/configuration/#complete-example): `secrets/apps.toml`, `secrets/api-keys.toml` with the hash, and `secrets/webhooks.toml` with the text in `secrets/webhook`.

## Start it

```yaml
# compose.yaml
services:
  sous-push:
    image: ghcr.io/cookiemonsterdev/sous-push:1.0.0
    restart: unless-stopped
    ports: ["127.0.0.1:8080:8080"]
    volumes: ["sous-push-data:/data"]
    stop_grace_period: 45s
    environment:
      SOUS_PUSH_APPS_FILE: /run/secrets/apps
      SOUS_PUSH_API_KEYS_FILE: /run/secrets/api-keys
      SOUS_PUSH_WEBHOOKS_FILE: /run/secrets/webhooks
    secrets: [apps, api-keys, webhooks, apns-key, firebase, vapid-key]
secrets:
  apps: { file: secrets/apps.toml }
  api-keys: { file: secrets/api-keys.toml }
  webhooks: { file: secrets/webhooks.toml }
  apns-key: { file: secrets/apns-key.p8 }
  firebase: { file: secrets/firebase.json }
  vapid-key: { file: secrets/vapid-key.pem }
volumes:
  sous-push-data:
```

Run `docker compose up --detach`, and look at `docker compose logs`. A mistake in the configuration stops the node with a list of all problems. A node that works logs `listening`.

- **Put a [reverse proxy with TLS](#put-a-reverse-proxy-in-front-of-it) in front of it.** API keys and the content of messages are in the requests.
- **Keep the volume for `/data` on a local disk.** It has the database. SQLite's locks do not work on a network file system, and the file gets damaged.
- **Leave the secret files readable.** Compose mounts them with their own permissions, and the image runs as the user `65532`. The folder keeps other users out.
- **Give the node 45 seconds to stop.** [Stopping a node](../../reference/configuration/#stopping-a-node) says why.

`GET /health/live` answers while the process runs, and `GET /health/ready` while it can take messages. The image has a health check.

## Run it without Docker

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) also has the program for Linux and macOS, on `amd64` and `arm64`. This downloads the one for Linux on `amd64`, checks and installs it:

```sh
version=1.0.0
archive="sous-push_${version}_linux_amd64.tar.gz"
release="https://github.com/cookieMonsterDev/kitchen/releases/download/sous-push-v${version}"
curl -fLO "$release/$archive" -O "$release/sous-push_${version}_checksums.txt"
sha256sum --check --ignore-missing "sous-push_${version}_checksums.txt" &&
  tar -xzf "$archive" sous-push &&
  sudo install sous-push /usr/local/bin/
```

Linux needs glibc 2.39 or later, as in Debian 13 and Ubuntu 24.04. Use the image on older ones and on Alpine.

Put the files from [above](#create-the-secrets) into `/etc/sous-push`, readable only by root. With systemd, this service passes them on and keeps the database in `/var/lib/sous-push`:

```ini
# /etc/systemd/system/sous-push.service
[Unit]
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/sous-push
DynamicUser=yes
StateDirectory=sous-push
LoadCredential=apps:/etc/sous-push/apps.toml
LoadCredential=api-keys:/etc/sous-push/api-keys.toml
LoadCredential=webhooks:/etc/sous-push/webhooks.toml
LoadCredential=apns-key:/etc/sous-push/apns-key.p8
LoadCredential=firebase:/etc/sous-push/firebase.json
LoadCredential=vapid-key:/etc/sous-push/vapid-key.pem
Environment=SOUS_PUSH_LISTEN_ADDR=127.0.0.1:8080
Environment=SOUS_PUSH_DATABASE_PATH=/var/lib/sous-push/sous-push.db
Environment=SOUS_PUSH_APPS_FILE=%d/apps
Environment=SOUS_PUSH_API_KEYS_FILE=%d/api-keys
Environment=SOUS_PUSH_WEBHOOKS_FILE=%d/webhooks
Restart=always
RestartSec=5
TimeoutStopSec=45

[Install]
WantedBy=multi-user.target
```

In `apps.toml`, the files of the keys are then in `/run/credentials/sous-push.service/`, for example `key_file = "/run/credentials/sous-push.service/apns-key"`. Start the service with `sudo systemctl enable --now sous-push`.

## Put a reverse proxy in front of it

This example is for [nginx](https://nginx.org) on the machine of the node:

```nginx
# /etc/nginx/conf.d/sous-push.conf
upstream sous_push {
    server 127.0.0.1:8080;
    keepalive 32;
    keepalive_timeout 60s;
}

server {
    listen 443 ssl;
    server_name push.example.com;
    ssl_certificate /etc/letsencrypt/live/push.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/push.example.com/privkey.pem;

    client_max_body_size 5m;

    location /v1/ {
        proxy_pass http://sous_push;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
    }
}
```

- **`client_max_body_size`** is only 1 MB by default. A [batch of messages](../../reference/api/#send-several-messages) can have 4 MiB.
- **`keepalive_timeout`** must stay below the 75 seconds after which a node closes idle connections itself.
- **The access log** has the IDs of your users, because they are in the paths. An [erasure](../../reference/api/#erase-a-user) does not reach it.

If only your backend uses sous-push, allow only its addresses. If your apps register devices themselves, only `/v1/client/` has to be open to everyone:

```nginx
location /v1/client/ {
    proxy_pass http://sous_push;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
}

location /v1/ {
    allow 10.0.0.0/8; # your backend
    deny all;
    proxy_pass http://sous_push;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
}
```

## Run several nodes

Several nodes share the work and take over from each other. They need a PostgreSQL database instead of the SQLite file. The tests use PostgreSQL 18.

1. **Create an empty database** and a user that may create tables in it:

   ```sql
   CREATE USER sous_push PASSWORD '...';
   CREATE DATABASE sous_push OWNER sous_push;
   ```

2. **Put its URL into a file,** `secrets/database-url`. Encode special characters of the password, such as `%23` for `#`:

   ```text
   postgres://sous_push:<password>@db.example.com/sous_push?sslmode=verify-full
   ```

   With `verify-full` the connection is encrypted, and the server has to prove its name. Without `sslmode`, a connection may be unencrypted. [PostgreSQL](../../reference/configuration/#postgresql) has all parameters.

3. **Give every node the same configuration,** with `SOUS_PUSH_DATABASE_URL_FILE: /run/secrets/database-url` and the secret of that name. The volume for `/data` is no longer needed.

Then put a load balancer in front of the nodes, with `/health/ready` as its health check. Any node can answer any request.

- **Allow 14 connections for each node,** and some more for the time in which old and new nodes run next to each other. A pooler such as PgBouncer needs session mode, a `default_pool_size` for all of them, and `ignore_startup_parameters = extra_float_digits`.
- **Keep the database close.** A message is accepted when it is stored, so each request waits for the database.
- **Limits of API keys add up.** Each node counts for itself, so two nodes allow twice as much. The quota of Firebase, [`messages_per_minute`](../../reference/configuration/#firebase), is shared between the nodes.

A node does not move data from a SQLite file to PostgreSQL. After a switch, the devices are unknown until your apps register again, which they [do at every start](../devices/).

### Keep the clocks in sync

A node knows by the time whether another one still works. Run NTP on every machine. With PostgreSQL, a node compares its clock with that of the database. From a difference of 2 seconds it logs `the clocks of this node and of the database differ`. Above 2.5 seconds, `/health/ready` answers `503` until the clock is right, so that the load balancer uses the other nodes. The node itself goes on with its work.

## When a node crashes

Accepted messages are in the database, so none is lost. But nobody knows which of those in memory the node had already sent:

- **They wait for 25 to 35 seconds.** Then the lease of the dead node is over, and another node takes its messages. The same is true for one node that starts again right after a crash: it does not get its old messages back sooner. Login codes wait too. A shorter [`SOUS_PUSH_LEASE_SECONDS`](../../reference/configuration/) makes this faster, but a short outage of the database then stops the sending sooner.
- **Some can be sent twice.** These are the ones that a provider already had, but whose result was not stored yet. There are never more than 8,192 for each node that crashes, and mostly only a few. A repeated message has the same identifier for the device, so where the platform can, it replaces the first one instead of showing a second.
- **Their story says so.** It has a wait with the reason [`node_stopped`](../../reference/reasons/).

New messages, and those that already waited for a later time, go to the other nodes without a delay. A node that is stopped with `SIGTERM` gives its messages back at once, so an upgrade does not cause this wait.

## Back up the database

Back up PostgreSQL like your other databases, for example with `pg_dump`. For SQLite, this writes a copy to `backup/` while the node runs:

```sh
docker run --rm --volumes-from "$(docker compose ps --quiet sous-push)" \
  --volume "$PWD/backup:/backup" alpine sh -c "
    apk add --quiet sqlite
    umask 077 # the database has the addresses of devices
    sqlite3 /data/sous-push.db \"VACUUM INTO '/backup/sous-push-$(date +%F-%H%M).db'\""
```

A plain copy of the file can be incomplete, and the command `.backup` of `sqlite3` begins again whenever the node writes, so it may never end. The image has no `sqlite3`, so another container runs it.

To restore the copy, stop the node, replace the database with it, and delete `sous-push.db-wal` and `sous-push.db-shm` next to it. The file must belong to the user `65532` in the image. Remember that an old copy knows old things:

- **Messages that waited at the time of the backup are sent again,** unless they have expired since.
- **Devices that registered later are missing** until the app is opened again.
- **Users who were erased later are back.** Erase them again.

If you lose the database without a copy, your apps fill it again as they are opened. What you lose are the messages that waited and the records.

## Plan the size of the database

Finished messages stay for [`SOUS_PUSH_RETENTION_DAYS`](../../reference/configuration/#retention), 30 days by default, so that you can ask what happened to them. These are estimates for each row in SQLite:

| Record | Bytes | Stays |
| --- | --- | --- |
| Message | 70 | Retention |
| Delivery, one for each device | 90 to 130 | Retention |
| `Idempotency-Key` | 100 | 24 hours |
| Device | 300 to 700 | Until it is removed, and then the retention |
| Delivery that waits | 250, and the content of its message | Until it is sent or expires, at most 28 days |
| Event that your webhook did not take | 300 | [About 3 days](../webhooks/#retries), and then the retention |

One million messages a day to one device each take about 200 MB a day, or 6 GB in 30 days. If that is too much, keep the records for a shorter time:

```yaml
environment:
  SOUS_PUSH_RETENTION_DAYS: 7
```

**The file of SQLite does not shrink by itself.** New records use the free space again, so after the first 30 days it grows only when you send more. To give space back to the system, stop the node and run `VACUUM`. It needs free space of up to twice the size of the database:

```sh
docker compose stop
docker run --rm --volumes-from "$(docker compose ps --all --quiet sous-push)" alpine \
  sh -c 'apk add --quiet sqlite && sqlite3 /data/sous-push.db VACUUM'
docker compose start
```

PostgreSQL uses the space again after its autovacuum.

## Upgrade

Change the version in the Compose file, or build your image again, and run `docker compose up --detach`. Without Docker, install the new program and restart the service.

With one node, the API is away for a moment. With several nodes, replace one after the other, and wait until the load balancer uses the new one: it works with the database next to nodes of the previous version. A few requests can fail even then, when a node closes their connections. Let your backend repeat them with the same [`Idempotency-Key`](../../reference/api/#repeat-a-request-safely).

A node changes the tables of the database when it starts, if its version needs that. An older version still starts with them, so you can go back. It also ignores variables that it does not know. It does not ignore an unknown field in the TOML files: use a new field only after all nodes have the new version, and remove it before you go back.

## Change keys

- **API key:** see [API keys](../../reference/configuration/#api-keys).
- **Webhook:** see [Change the secret](../webhooks/#change-the-secret).
- **Client tokens:** see [Client tokens](../../reference/api/#client-tokens).
- **Apple and Firebase:** put the new key into the configuration and restart. Delete the old one in the account of the provider after that.
- **Web Push:** never replace the key alone. Browsers take messages only from the key with which they subscribed, so [give both](../../reference/configuration/#web-push) for a while.

## When something fails

Nodes repeat what failed, and go on by themselves when the cause is gone. Do not restart them.

| What fails | What happens | What to do |
| --- | --- | --- |
| A provider or the way to it | Its messages wait, or fail at once if they would expire first. Other providers go on | Look at the [state of the providers](../../reference/api/#look-at-the-providers). Mostly nothing |
| The credentials of an app | The same, with an [alert](../../reference/reasons/#reasons-for-an-alert). With [Web Push](../../providers/web-push/#problems), the first messages fail | Repair the configuration and restart |
| PostgreSQL | The API answers `503`, and `/health/ready` too. No new messages are sent. If it takes longer than the lease, messages whose result could not be stored are sent again. A node that starts meanwhile stops | Repair the database. Let Docker or systemd start stopped nodes again |
| The disk of the database is full | The API answers `503`, and [`/health/ready`](../../reference/api/#check-the-health) says why. Accepted messages stay | Free some space. With SQLite, keep `sous-push.db-wal` and `sous-push.db-shm`. They are part of the database |
| Your webhook | Events wait, and are tried for [about 3 days](../webhooks/#retries). Messages are not affected | Repair it, and [send failed events again](../../reference/api/#send-events-again) |
| The collector of telemetry | Nothing changes. Its data is dropped | Repair it |

[Sending](../sending/#what-happens-when-a-provider-has-a-problem) lists the waits after a failure of a provider. When most requests to a provider fail, a node sends nothing to it for 5 seconds, and then for up to 5 minutes. After each of these pauses, one message tries first.

### Records that a node cannot read

A record can be damaged, or come from a newer version after you went back to an older one. It holds up nothing else, and the log has an error with the ID of its message or batch, or the name of its app:

- A message waits with the reason [`stored_data_unreadable`](../../reference/reasons/), and fails when it expires.
- A message for a device that cannot be read waits with the same reason. The other devices of the user get it.
- The API leaves messages, devices, alerts and batches of events out of its lists.
- When such a device is removed, there is no event.

If the database refuses the result of a message, the log has an error with its ID, and nothing of the result is stored. The message stays `sending` until this node stops. Then it is sent again, if it has not expired.
