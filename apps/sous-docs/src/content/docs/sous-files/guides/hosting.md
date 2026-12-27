---
title: Hosting
description: Run sous-files on a server with or without Docker, keep its secrets in files, back it up and upgrade it.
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

The page of your [storage provider](../storage/#providers) has its settings, and the permissions, CORS and lifecycle rules that the bucket needs. [Configuration](../../reference/configuration/) has every field.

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

- **Put a reverse proxy with TLS in front of it.** API keys and presigned URLs are in the requests.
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
TimeoutStopSec=45

[Install]
WantedBy=multi-user.target
```

For recipes, add `recipes.toml` in the same way, with one more `LoadCredential` and `SOUS_FILES_RECIPES_FILE`. Start the service with `sudo systemctl enable --now sous-files`. The reverse proxy with TLS and the local disk are as important as with Docker.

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
- **Limits per node add up.** Those for [requests of an API key](../../reference/configuration/#api-keys) and for webhooks apply to each node.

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

## Upgrade

Change the version in the Compose file, or build your image again, and run `docker compose up --detach`. Without Docker, install the new program and restart the service. With several nodes, replace one after the other, with `docker compose up --detach --no-deps <service>` for each: a new version works with the database next to the previous one. A variable that an older version does not know is only logged, so a rollback starts too. A recipe that it does not know stops it: give the nodes recipes with something new, such as a [`probe`](../processing/#only-examine-files) or a [`quality`](../processing/#jobs), only after all of them have the new version, and take it out before a rollback. Give each node [45 seconds to stop](../../reference/configuration/#stopping-a-node).

## Rotate secrets

- **Webhook:** see [Rotate the secret](../webhooks/#rotate-the-secret).
- **API key:** see [API keys](../../reference/configuration/#api-keys).
- **Bucket:** configure the new credentials and restart. URLs signed with the old ones work until you delete those credentials.
