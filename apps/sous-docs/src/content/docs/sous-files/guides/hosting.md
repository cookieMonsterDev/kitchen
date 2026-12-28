---
title: Hosting
description: Run sous-files on a server with or without Docker, put a reverse proxy in front of it, back it up, upgrade it, and know what to do when something fails.
order: 5
---

sous-files is one program with a SQLite file or a [PostgreSQL database](#use-several-machines), and runs best from its Docker image, which includes ffmpeg. It also runs [without Docker](#run-it-without-docker).

## Get the image

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) has an image for `amd64` and `arm64`:

```sh
docker pull ghcr.io/cookiemonsterdev/sous-files:1.0.0
```

Name a version, so that an [upgrade](#upgrade) happens only when you want it. The tag `latest` is the newest release. To build the image yourself, run this in the root of the [repository](https://github.com/cookieMonsterDev/kitchen), and use the name `sous-files` in the files below:

```sh
docker build -f apps/sous-files/Dockerfile -t sous-files .
```

Use the architecture of your machine: the [sandbox](../processing/#security) around ffmpeg does not work under emulation.

The image contains ffmpeg under the GNU GPL. Running it on your own servers asks nothing of you, but [distributing it does](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/README.md#licenses).

## Create the secrets

```sh
mkdir -p secrets && chmod 700 secrets && echo '*' > secrets/.gitignore
echo "whsec_$(openssl rand -base64 32)" > secrets/webhook
openssl rand -hex 32 | tr -d '\n' > secrets/api-key
openssl dgst -sha256 -r < secrets/api-key | cut -d' ' -f1
```

`secrets/api-key` is for your backend. The last command prints its hash, which is all that sous-files needs to know:

```toml
# secrets/api-keys.toml
[web]
secret_sha256 = "<64 hexadecimal digits>"
buckets = ["photos"]
key_prefixes = ["users/"]
```

```toml
# secrets/buckets.toml. The name of the table is the alias that requests use.
[photos]
provider = "r2"
bucket = "example-photos"
endpoint = "https://<account-id>.r2.cloudflarestorage.com"
access_key_id = "..."
secret_access_key = "..."
max_file_bytes = 20_000_000
content_types = ["image/jpeg", "image/png", "image/webp"]
```

The page of your [storage provider](../storage/#providers) has its settings, and the permissions, CORS and lifecycle rules that the bucket needs. [Configuration](../../reference/configuration/) has every field. If [several services](../webhooks/#several-services) share sous-files, each can have its own API key and webhook.

## Start it

```yaml
# compose.yaml
services:
  sous-files:
    image: ghcr.io/cookiemonsterdev/sous-files:1.0.0
    restart: unless-stopped
    ports: ["127.0.0.1:8080:8080"]
    volumes: ["sous-files-data:/data"]
    stop_grace_period: 45s
    environment:
      SOUS_FILES_WEBHOOK_URL: https://api.example.com/webhooks/files
      SOUS_FILES_WEBHOOK_SECRETS_FILE: /run/secrets/webhook
      SOUS_FILES_BUCKETS_FILE: /run/secrets/buckets
      SOUS_FILES_API_KEYS_FILE: /run/secrets/api-keys
      SOUS_FILES_RECIPES_FILE: /etc/sous-files/recipes.toml
    configs: [{ source: recipes, target: /etc/sous-files/recipes.toml }]
    secrets: [webhook, buckets, api-keys]
configs:
  recipes: { file: recipes.toml }
secrets:
  webhook: { file: secrets/webhook }
  buckets: { file: secrets/buckets.toml }
  api-keys: { file: secrets/api-keys.toml }
volumes:
  sous-files-data:
```

- **Put a [reverse proxy with TLS](#put-a-reverse-proxy-in-front-of-it) in front of it.** API keys and presigned URLs are in the requests.
- **Keep the volume for `/data` on a local disk.** It has the database. SQLite's locks do not work on a network file system, and the file gets damaged.
- **Leave the secret files readable.** Compose mounts them with their own permissions, and the image runs as the user `10001`. The folder keeps other users out.
- **Write your [recipes](../processing/#turn-it-on) into `recipes.toml`,** or remove the three places that name them when nothing is processed.

`GET /health/live` answers while the process runs, and `GET /health/ready` while it can read its database. The image has a health check. [Telemetry](../telemetry/) covers logs, traces and metrics.

## Run it without Docker

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) also has the program for Linux and macOS, on `amd64` and `arm64`. This downloads the one for Linux on `amd64`, checks and installs it:

```sh
version=1.0.0
archive="sous-files_${version}_linux_amd64.tar.gz"
release="https://github.com/cookieMonsterDev/kitchen/releases/download/sous-files-v${version}"
curl -fLO "$release/$archive" -O "$release/sous-files_${version}_checksums.txt"
sha256sum --check --ignore-missing "sous-files_${version}_checksums.txt" &&
  tar -xzf "$archive" sous-files &&
  sudo install sous-files /usr/local/bin/
```

With the [GitHub CLI](https://cli.github.com), `gh attestation verify "$archive" --repo cookieMonsterDev/kitchen` also proves that this repository built it.

- **Linux needs glibc 2.39 or later,** as in Debian 13 and Ubuntu 24.04. Use the image on older ones and on Alpine.
- **ffmpeg is not included.** Nodes that [process files](../processing/#turn-it-on) need `ffmpeg` and `ffprobe` in the `PATH`. Install them below `/usr`, because the sandbox around them allows no other folder. Many distributions have a version that is too old.
- **macOS is for development.** The [sandbox](../processing/#security) around ffmpeg is incomplete there.

Put `webhook`, `buckets.toml` and `api-keys.toml` from [above](#create-the-secrets) into `/etc/sous-files`, readable only by root. With systemd, this service passes them on and keeps the database in `/var/lib/sous-files`:

```ini
# /etc/systemd/system/sous-files.service
[Unit]
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/sous-files
DynamicUser=yes
StateDirectory=sous-files
LoadCredential=webhook:/etc/sous-files/webhook
LoadCredential=buckets:/etc/sous-files/buckets.toml
LoadCredential=api-keys:/etc/sous-files/api-keys.toml
Environment=SOUS_FILES_LISTEN_ADDR=127.0.0.1:8080
Environment=SOUS_FILES_DATABASE_PATH=/var/lib/sous-files/sous-files.db
Environment=SOUS_FILES_WEBHOOK_URL=https://api.example.com/webhooks/files
Environment=SOUS_FILES_WEBHOOK_SECRETS_FILE=%d/webhook
Environment=SOUS_FILES_BUCKETS_FILE=%d/buckets
Environment=SOUS_FILES_API_KEYS_FILE=%d/api-keys
Restart=always
RestartSec=5
TimeoutStopSec=45

[Install]
WantedBy=multi-user.target
```

For recipes, add `recipes.toml` in the same way, with one more `LoadCredential` and `SOUS_FILES_RECIPES_FILE`. Start the service with `sudo systemctl enable --now sous-files`. `RestartSec=5` keeps systemd trying while a node cannot start, for example because its database is down. By default, it gives up after 5 starts in 10 seconds. The reverse proxy with TLS and the local disk are as important as with Docker.

## Put a reverse proxy in front of it

This example is for [nginx](https://nginx.org) on the machine of the node. [Configuration](../../reference/configuration/#network) says why a node needs each part:

```nginx
# /etc/nginx/conf.d/sous-files.conf
limit_conn_zone $binary_remote_addr zone=clients:10m;

upstream sous_files {
    server 127.0.0.1:8080;
    keepalive 32;
    keepalive_timeout 60s;
}

server {
    listen 443 ssl;
    server_name files.example.com;
    ssl_certificate /etc/letsencrypt/live/files.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/files.example.com/privkey.pem;

    limit_conn clients 100;
    limit_conn_status 429;

    location / {
        proxy_pass http://sous_files;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_request_buffering on;
    }
}
```

- **`keepalive_timeout`** must stay below the 75 seconds after which a node closes idle connections itself.
- **`limit_conn`** allows each address 100 open requests. More get `429` with a web page instead of the usual [JSON](../../reference/api/#errors). Your backend is one address too, so raise the number if it needs more. Behind another proxy, all clients share its address. nginx can [take theirs from a header](https://nginx.org/en/docs/http/ngx_http_realip_module.html), but let it accept that only from the addresses of this proxy.
- **`proxy_request_buffering`** keeps slow clients from holding connections to the node.
- **The access log** has the URL of every request, also with the `owner` and `external_id` by which your backend [lists uploads](../../reference/api/#list-uploads-jobs-and-events), and with a [token of bucket events](../bucket-events/) in the query. If your provider can send it only there, add a `location` for `/v1/bucket-events/` with the same `proxy_` lines and `access_log off`. The error log still has the URL of requests that fail.

## Run several nodes

Nodes that share a database share the work, and take over from each other after a crash. With SQLite they all run on one machine, with the same volume and the same variables. They do not write faster, but one node is enough for [10,000 requests per second](../../reference/performance/).

The usual reason for a second node is to keep conversions from slowing down the API. Give the two different [roles](../../reference/configuration/#roles):

```yaml
x-node: &node
  # … the service from above, but not `ports`
  environment: &variables
    SOUS_FILES_WEBHOOK_URL: https://api.example.com/webhooks/files
    # … and the other variables from above
services:
  api:
    <<: *node
    ports: ["127.0.0.1:8080:8080"]
    environment: { <<: *variables, SOUS_FILES_ROLE: api }
  processing:
    <<: *node
    mem_limit: 13g
    environment: { <<: *variables, SOUS_FILES_ROLE: processing }
```

Without a node of the role `processing` or `all`, jobs wait forever.

## Use several machines

Nodes on several machines need a PostgreSQL database instead of the SQLite file. The tests use PostgreSQL 18.

1. **Create an empty database** and a user that may create tables in it:

   ```sql
   CREATE USER sous_files PASSWORD '...';
   CREATE DATABASE sous_files OWNER sous_files;
   ```

2. **Put its URL into a file,** `secrets/database-url`. Encode special characters of the password, such as `%23` for `#`:

   ```text
   postgres://sous_files:<password>@db.example.com/sous_files?sslmode=verify-full
   ```

   With `verify-full` the connection is encrypted, and the server has to prove its name. If a private authority signed its certificate, mount that of the authority and add `&sslrootcert=/run/secrets/database-ca`. Without `sslmode`, a connection may be unencrypted.

3. **Give every node the same configuration,** with `SOUS_FILES_DATABASE_URL_FILE: /run/secrets/database-url` and the secret of that name. The volume for `/data` is no longer needed.

Then put a load balancer in front of the nodes that answer the API, with `/health/ready` as its health check. Also:

- **Keep the clocks in sync,** for example with NTP. A lease ends by the clock of the node that looks at it, so nodes repeat each other's work when their clocks differ by many seconds.
- **Keep the database close.** Each write needs several round trips, and only one node writes at a time. See [Performance](../../reference/performance/#postgresql).
- **Allow 17 connections for each node.** A pooler such as PgBouncer has to run in session mode.
- **Limits per node add up.** Those for [requests of an API key](../../reference/configuration/#api-keys) and for deliveries to a webhook apply to each node.

A node does not move data from a SQLite file to PostgreSQL. To switch, stop creating uploads, wait until all of them are finished and their webhooks delivered, and start the nodes with the new database. Your files and the records in your backend are not affected, but sous-files no longer knows the old uploads.

## Back up the database

Back up PostgreSQL like your other databases, for example with `pg_dump`. For SQLite, this writes a copy to `backup/` while nodes run. With several nodes, name one of their services, such as `api`:

```sh
docker run --rm --volumes-from "$(docker compose ps --quiet sous-files)" \
  --volume "$PWD/backup:/backup" alpine sh -c '
    apk add --quiet sqlite
    umask 077 # the database has webhook bodies and metadata of users
    sqlite3 /data/sous-files.db ".backup /backup/sous-files.db"'
```

A plain copy of the file can be incomplete. The image has no `sqlite3`, so another container runs it. Without Docker, run the last two commands as root, with the paths of your machine. To restore the copy, stop all nodes, replace the database with it, delete `sous-files.db-wal` and `sous-files.db-shm` next to it, and give the file to the owner of its folder, which is the user `10001` in the image.

## Limit the size of the database

sous-files keeps every record forever, unless you set a [retention](../../reference/configuration/#retention) period. Each upload with one job and its events takes about 3 KB. To delete the events after 30 days, and the uploads that failed after 90:

```yaml
environment:
  SOUS_FILES_EVENT_RETENTION_DAYS: 30
  SOUS_FILES_FAILED_UPLOAD_RETENTION_DAYS: 90
```

Before you also set `SOUS_FILES_COMPLETED_UPLOAD_RETENTION_DAYS`, remember that the files stay in the bucket, but sous-files no longer knows them. Your backend then has to delete them itself, with their outputs. If you want sous-files to do that, [delete the uploads](../../reference/api/#delete-an-upload) before the period ends.

What is deleted cannot be brought back, so [make a backup](#back-up-the-database) first. When there are many old records, the first round takes a while: for a million completed uploads, [a laptop](../../internals/design-decisions/#retention) took about 20 minutes with SQLite and 40 with PostgreSQL, without other work. The API goes on meanwhile, but [some writes wait longer](../../internals/design-decisions/#retention). A node logs `deleted old records` with their numbers at the end of a round.

**The file of SQLite does not shrink by itself.** New records reuse the space, so it only grows more slowly. What stays still adds up: here the completed uploads, and with a period for those, the bucket and key of each. To give the space back to the system, stop all nodes and run `VACUUM`. It needs free space of up to twice the size of the database:

```sh
docker compose stop
docker run --rm --volumes-from "$(docker compose ps --all --quiet sous-files)" alpine \
  sh -c 'apk add --quiet sqlite && sqlite3 /data/sous-files.db VACUUM'
docker compose start
```

PostgreSQL also reuses the space, after its autovacuum. `VACUUM FULL` gives it back to the system, but locks each table, so stop the nodes for that too.

## Upgrade

Change the version in the Compose file, or build your image again, and run `docker compose up --detach`. Without Docker, install the new program and restart the service. With several nodes, replace one after the other, with `docker compose up --detach --no-deps <service>` for each: a new version works with the database next to the previous one. A variable that an older version does not know is only logged, so a rollback starts too. A recipe that it does not know stops it: give the nodes recipes with something new, such as a [`probe`](../processing/#only-examine-files) or a [`quality`](../processing/#jobs), only after all of them have the new version, and take it out before a rollback. The same goes for the [`webhook` of an API key](../webhooks/#add-the-first-named-webhook). Give each node [45 seconds to stop](../../reference/configuration/#stopping-a-node).

With many uploads, update one node first, and continue with the others when its `/health/ready` answers `200`. Before that, a new version can change the database: with 1.5 million uploads, this took up to two minutes, in which the other nodes answered new uploads with `503`. With PostgreSQL, requests that read an upload also waited or failed for about 15 seconds. Do not update while `pg_dump` or another long query runs in PostgreSQL: it keeps the new version from changing a table, so the node stops after 5 seconds of waiting, and each restart repeats the whole change while nothing can be written.

## Rotate secrets

- **Webhook:** see [Rotate the secret](../webhooks/#rotate-the-secret).
- **API key:** see [API keys](../../reference/configuration/#api-keys).
- **Bucket:** configure the new credentials and restart. URLs signed with the old ones work until you delete those credentials.

## When something fails

Nodes repeat what failed, and go on by themselves when the cause is gone. Do not restart them: while the database is down or a disk is full, a node that starts can stop with an error. Clients that get `503` [send the same request again](../../reference/api/#repeat-a-request-safely).

- **`/health/ready`** only tests whether a node can read its database, so it can stay `200` in every case but the first. [Metrics and logs](../telemetry/#work-that-waits) show the others.
- **Jobs** that cannot run wait as `pending`, and are tried at least every 15 minutes. After 24 hours they fail with [`unavailable`](../processing/#failures), and you have to [retry](../../reference/api/#retry-a-job) them.

| What fails | What the nodes do | What clients see | What to do |
| --- | --- | --- | --- |
| The PostgreSQL server | Keep running, but are not ready. `/health/live` stays `200`. A node that [starts meanwhile](../../reference/configuration/#postgresql) stops | `503` with `Retry-After` | Repair the database. Let Docker or systemd start stopped nodes again |
| The disk of the SQLite file is full | Store nothing new, so checks, jobs and webhooks wait | Uploads can be read, and files downloaded. New uploads and other changes get `503` | Free some space, but keep `sous-files.db-wal` and `sous-files.db-shm`. They are part of the database |
| The bucket | Repeat checks and [deletions](../../reference/api/#delete-an-upload) at least every 15 minutes. Jobs wait | New uploads get `503`. Files cannot be sent or downloaded, and waiting uploads stay `pending` | Repair the bucket. An upload whose file is still missing after its [grace period](../../reference/configuration/) then becomes `expired`, and the client needs a new one |
| The webhook endpoint | Try each event for [about 3 days](../webhooks/#retries), and then mark it as `failed` | Nothing. Uploads still complete | Repair the endpoint. The next try can be 6 hours away. [Redeliver](../../reference/api/#redeliver-an-event) events that are `failed`, or that you need sooner |
| The disk for [temporary files](../processing/#temporary-disk) is full | Jobs wait | Uploads still complete | Free some space |
