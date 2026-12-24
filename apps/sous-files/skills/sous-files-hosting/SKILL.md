---
name: sous-files-hosting
description: >
  Use when running sous-files: the Docker image, environment variables and secret files, connecting
  buckets at AWS S3, Cloudflare R2, Backblaze B2, DigitalOcean Spaces, Wasabi, Google Cloud Storage,
  Azure Blob Storage, SeaweedFS, Garage or Ceph, CORS, permissions, lifecycle rules, bucket events,
  API keys, several nodes on one machine, the SQLite database and its backup, telemetry with
  OpenTelemetry or Sentry, upgrades, or a node that does not start.
metadata:
  purpose: >-
    Takes a project from nothing to a running, secured sous-files with a connected bucket, and
    keeps it running: several nodes, limits, backup, monitoring and upgrades.
  type: lifecycle
  library: 'sous-files'
  library_version: '0.1.0'
requires:
  - sous-files
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-files/README.md'
  - 'cookieMonsterDev/kitchen:apps/sous-files/Dockerfile'
  - 'cookieMonsterDev/kitchen:apps/sous-files/docs/configuration.md'
  - 'cookieMonsterDev/kitchen:apps/sous-files/docs/storage.md'
  - 'cookieMonsterDev/kitchen:apps/sous-files/docs/bucket-events.md'
  - 'cookieMonsterDev/kitchen:apps/sous-files/docs/telemetry.md'
  - 'cookieMonsterDev/kitchen:apps/sous-files/docs/performance.md'
---

# sous-files hosting

This skill builds on `sous-files`. Read it first for the rules every task shares.

## Setup

Build the image from the root of the repository, create the secrets, and start it with Docker
Compose:

```sh
docker build -f apps/sous-files/Dockerfile -t sous-files .

mkdir -p secrets && chmod 700 secrets && echo '*' > secrets/.gitignore
echo "whsec_$(openssl rand -base64 32)" > secrets/webhook
openssl rand -hex 32 | tr -d '\n' > secrets/api-key
openssl dgst -sha256 -r < secrets/api-key | cut -d' ' -f1
```

`secrets/api-key` is for your backend. The last command prints its hash for `api-keys.toml`.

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

```toml
# secrets/api-keys.toml. Only the hash of the secret is configured.
[web]
secret_sha256 = "<64 hexadecimal digits>"
buckets = ["photos"]
key_prefixes = ["users/"]
```

```yaml
# compose.yaml
services:
  sous-files:
    image: sous-files
    restart: unless-stopped
    ports: ["127.0.0.1:8080:8080"] # behind a reverse proxy with TLS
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

Compose mounts secrets with the permissions of the files, and the image runs as user `10001`. So
leave the files readable, and let the folder keep other users out. Remove the recipes when nothing
is processed.

## Core Patterns

### Connect the bucket

1. **Keep the bucket private.** Serve files through your backend, or a CDN with signed cookies or
   URLs, and only after `upload.completed`.
2. **Credentials** that reach only this bucket, with the rights to read, write, delete and list.
   Without the right to list, S3 answers `403` for a missing file, and no upload can be created. An
   account key of Azure opens the whole storage account, so use one with nothing else in it.
3. **CORS**, when browsers send files. The bucket must allow `PUT` from your site and every header
   of the presigned request.
4. **A lifecycle rule** that deletes unfinished multipart uploads and, with versioning, old
   versions.
5. **Bucket events**, optional. They start the check even when the client disappears after the
   upload.

[Storage](../../docs/storage.md) has the commands for each provider and says what was never tested
with a real account. [Bucket events](../../docs/bucket-events.md) has the setup of each sender. When
clients reach the bucket under another address than sous-files, set `public_endpoint`.

### Run several nodes

Nodes share one SQLite file, so all run on one machine, with the same volume and the same variables.
They share the work and take over from each other after a crash, but do not write faster: one node
is enough for [10,000 requests per second](../../docs/performance.md). Two containers with separate
roles keep conversions from slowing down the API:

```yaml
x-node: &node
  image: sous-files
  # … and the rest of the service from above, but not `ports`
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
    mem_limit: 10g
    environment: { <<: *variables, SOUS_FILES_ROLE: processing }
```

Without a node of the role `processing` or `all`, jobs wait forever.

### Watch it

- `GET /health/live` answers while the process runs, `GET /health/ready` while it can read its
  database. The image has a health check.
- JSON logs go to standard output. With `SOUS_FILES_OTEL_ENABLED=true`, traces, metrics and logs
  also go to a service that accepts OTLP over HTTP. [Telemetry](../../docs/telemetry.md) has the
  settings for a collector and for Sentry.
- When events show `timeout` although your backend has handled them, it gets too many at once. Lower
  `SOUS_FILES_MAX_CONCURRENT_DELIVERIES`.
- Alert on webhooks that fail for hours, on jobs that end with `unavailable`, and on a full disk.

### Back up and restore

```sh
umask 077 # the database has webhook bodies and metadata of users
sqlite3 /data/sous-files.db ".backup /backup/sous-files.db"
```

A plain copy of the file can be incomplete. The image has no `sqlite3`: run it on the host or in
another container with the same volume.

### Upgrade

Replace one node after the other: a new version works with the database next to the previous one.
Give each `SIGTERM` 45 seconds. A variable that an older version does not know is only logged, so a
rollback starts too.

### Rotate secrets

- **Webhook:** put the new secret first, `whsec_new whsec_old`, restart, switch your backend, then
  remove the old one.
- **API key:** add a second key, move your backend to it, and keep the old one until its uploads
  have ended. If the secret leaked, replace `secret_sha256` under the same name instead, and
  restart.
- **Bucket:** configure the new credentials and restart. URLs signed with the old ones work until
  you delete those credentials.

## Common Mistakes

- **CRITICAL — A public bucket.** Everybody can then open a file before it was checked, and every
  original with its GPS position. See [Connect the bucket](#connect-the-bucket).
- **CRITICAL — The database on a network file system, or nodes on several machines.** SQLite's
  locks do not work there, and the file gets damaged. Use a local disk and one machine.
- **CRITICAL — No volume for `/data`.** A new container then starts with an empty database, and
  uploads and undelivered webhooks are lost.
- **HIGH — Trusting a completed file at `b2`, `spaces`, `wasabi` or `garage`.** Until the URL
  expires, its client can store something else under the same key. For files of people you do not
  trust, use another provider, or limit the damage: a new, unpredictable `key` for each upload, a
  short `SOUS_FILES_UPLOAD_URL_LIFETIME_SECONDS`, and a promised checksum where the
  [provider enforces it](../../docs/storage.md#providers).
- **HIGH — Serving port 8080 to the internet without TLS.** API keys and presigned URLs cross it in
  plain text.
- **HIGH — Docker's default of 10 seconds to stop.** Work is cut off and repeated. Set
  `stop_grace_period: 45s`.
- **HIGH — Less memory than the jobs may use.** The system then kills the node. Compare the limits
  in `sous-files-recipes` with the machine.
- **HIGH — A `tmpfs` without a size for `/tmp`.** Files of jobs then use up the memory.
- **MEDIUM — An `--env-file` with TOML in it.** It cannot hold several lines. Use the `_FILE`
  variables.
- **MEDIUM — Running the `amd64` image under emulation on an ARM Mac.** The sandbox for ffmpeg does
  not work there. Build the image for `arm64`.
- **MEDIUM — Distributing the image without the source offer.** Its ffmpeg is under the GPL. The
  README says what that means.

## Completion

- `/health/ready` answers `200`, and the log has no warning about buckets, Landlock or unknown
  variables.
- An upload from the real client completes, in the browser too, and its webhook arrives.
- After `docker compose down` and `docker compose up -d` the same upload can still be read.
- Secrets are only in files that are not committed.

## References

- [Configuration](../../docs/configuration.md): every variable, bucket field and API key field.
- [Storage](../../docs/storage.md), [bucket events](../../docs/bucket-events.md) and
  [telemetry](../../docs/telemetry.md).
- [README](../../README.md#licenses): the licenses, and what the GPL asks for.
