---
name: sous-files-hosting
description: >
  Use when running sous-files: the Docker image, environment variables and secret files, connecting
  buckets at AWS S3, Cloudflare R2, Backblaze B2, DigitalOcean Spaces, Wasabi, Google Cloud Storage,
  Azure Blob Storage, SeaweedFS, Garage or Ceph, CORS, permissions, lifecycle rules, bucket events,
  API keys, webhooks for several services, several nodes on one machine or on several, the SQLite or
  PostgreSQL database and its backup, telemetry with OpenTelemetry or Sentry, upgrades, or a node
  that does not start.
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
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/hosting.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/reference/configuration.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/webhooks.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/storage.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/providers/amazon-s3.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/providers/azure-blob-storage.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/bucket-events.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/telemetry.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/reference/performance.md'
---

# sous-files hosting

This skill builds on `sous-files`. Read it first for the rules every task shares.

## Setup

Follow the [hosting guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/): take the image of a release or build it,
create the files with the secrets, and start it with Docker Compose. Without Docker, use the program
of a release and the [systemd service](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#run-it-without-docker)
of the guide. The program does not include ffmpeg. The
[page of the provider](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#providers) has the table for `buckets.toml`. Keep to this:

- Each secret is in a file that is not committed, named in a `_FILE` variable.
- `api-keys.toml` has only the hash of an API key. The key itself goes to your backend.
- The database is on a local disk, unless it is PostgreSQL. With Docker, `/data` is a volume.
- The port is bound to `127.0.0.1`, behind a reverse proxy with TLS. The guide has an
  [example for nginx](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#put-a-reverse-proxy-in-front-of-it).
- `stop_grace_period` is `45s`, or `TimeoutStopSec` with systemd.
- With Docker, the secret files stay readable, and their folder keeps other users out, because the image runs as
  user `10001`.

## Core Patterns

### Connect the bucket

1. **Keep the bucket private.** Serve files with download URLs (see `sous-files-uploads`), through
   your backend, or with a CDN that has signed cookies or URLs, and only after `upload.completed`.
   `SOUS_FILES_MAX_DOWNLOAD_URL_LIFETIME_SECONDS` limits how long a download URL can work.
2. **Credentials** that reach only this bucket, with the rights to read, write, delete and list.
   Without the right to list, S3 answers `403` for a missing file, and no upload can be created. An
   account key of Azure opens the whole storage account, so use one with nothing else in it.
3. **CORS**, when browsers send files. The bucket must allow `PUT` from your site and every header
   of the presigned request.
4. **A lifecycle rule** that deletes unfinished multipart uploads and, with versioning, old
   versions.
5. **Bucket events**, optional. They start the check even when the client disappears after the
   upload.

The [page of each provider](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#providers) has the settings and commands for all of
this, and says what was never tested with a real account. When clients reach the bucket under
another address than sous-files, set `public_endpoint`.

### Share it between services

Give each service its own API key, and its own webhook in `SOUS_FILES_WEBHOOKS`, which the `webhook`
of the API key names. It then gets only the events of its own uploads, signed with its own secrets.
An API key without `webhook` uses `SOUS_FILES_WEBHOOK_URL` and `SOUS_FILES_WEBHOOK_SECRETS`. The
[guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/webhooks/#several-services) has examples for
separate buckets and for one bucket with `key_prefixes`.

- Update all nodes before you add `SOUS_FILES_WEBHOOKS`: an older node sends every event to the
  default webhook.
- Remove an API key only when none of its events is `pending`. With named webhooks, they otherwise
  wait until the API key is back.
- Keep the last table in `SOUS_FILES_WEBHOOKS` until then, even if no API key names it. Without it,
  the default webhook gets the waiting events of the removed service.

### Run several nodes

Nodes that share a database share the work and take over from each other after a crash. With SQLite
all run on one machine, with the same volume and the same variables. For nodes on several machines,
set `SOUS_FILES_DATABASE_URL` to a PostgreSQL database and follow
[the guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#use-several-machines):
the URL is a secret, uses `sslmode=verify-full`, and the clocks of the machines are in sync. MySQL
is not supported.

More nodes do not write faster: one with SQLite is
[enough for most apps](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/performance/).
Use a second one to keep conversions from slowing down the API: one container with
`SOUS_FILES_ROLE=api` and one with `processing`, as in the
[guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#run-several-nodes).
Without a node of the role `processing` or `all`, jobs wait forever.

### Limit the database

Records are kept forever by default. `SOUS_FILES_EVENT_RETENTION_DAYS`,
`SOUS_FILES_FAILED_UPLOAD_RETENTION_DAYS` and `SOUS_FILES_COMPLETED_UPLOAD_RETENTION_DAYS` delete
old ones after 7 days or more: ended events from their creation, uploads from the last thing that
happened to them. See
[Retention](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/configuration/#retention).

- Set the last one only when the user has agreed: the files stay in the bucket, but sous-files can no
  longer sign downloads of them, process them or delete them. Their keys stay taken.
- Uploads without a record answer `404`, and their `Idempotency-Key` is free again.
- A clock that is ahead deletes records too early. Check NTP first.
- The SQLite file does not shrink without a `VACUUM` while all nodes are stopped.

### Watch it

- `GET /health/live` answers while the process runs, `GET /health/ready` while it can read its
  database. The image has a health check.
- JSON logs go to standard output. With `SOUS_FILES_OTEL_ENABLED=true`, traces, metrics and logs
  also go to a service that accepts OTLP over HTTP. [Telemetry](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/telemetry/) has the
  settings for a collector and for Sentry.
- When events show `timeout` although your backend has handled them, it gets too many at once. Lower
  `SOUS_FILES_MAX_CONCURRENT_DELIVERIES`, which is the limit of a node for each webhook.
- Alert on webhooks that fail for hours, on jobs that end with `unavailable`, and on a full disk.
- With metrics, alert when `sous_files.queue.oldest.age` stays above a few minutes: the nodes do not
  keep up. Also alert when `sous_files.event.pending` keeps growing, on deliveries, checks and
  deletions with the outcome `failed`, and on jobs with `postponed`. Nodes that share a database
  report the same numbers: take the highest, not the sum. See
  [Work that waits](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/telemetry/#work-that-waits).
- An outage of the database logs `cannot take work` once, `still cannot take work` every 5 minutes, and
  `can take work again` at its end.
- When the database, the bucket, the webhook endpoint or a disk fails, follow
  [When something fails](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#when-something-fails).

### Back up, upgrade and rotate secrets

The guide has the steps to [back up](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#back-up-the-database),
[upgrade](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#upgrade) and [rotate secrets](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/#rotate-secrets).

- Never copy the database file of a running node: the copy can be incomplete.
- Replace one node after the other. A new version works with the database next to the previous one.
  Change the recipes to something new only after all nodes have the new version.
- Keep an old secret until nothing uses it. If an API key leaked, replace its hash under the same
  name at once.

## Common Mistakes

- **CRITICAL — A public bucket.** Everybody can then open a file before it was checked, and every
  original with its GPS position. See [Connect the bucket](#connect-the-bucket).
- **CRITICAL — A SQLite file on a network file system, or shared by several machines.** Its locks do
  not work there, and the file gets damaged. Use a local disk and one machine, or PostgreSQL.
- **CRITICAL — No volume for `/data` with SQLite.** A new container then starts with an empty database, and
  uploads and undelivered webhooks are lost.
- **HIGH — Trusting a completed file at `b2`, `spaces`, `wasabi` or `garage`.** Until the URL
  expires, its client can store something else under the same key. For files of people you do not
  trust, use another provider, or limit the damage: a new, unpredictable `key` for each upload, a
  short `SOUS_FILES_UPLOAD_URL_LIFETIME_SECONDS`, and a promised checksum where the
  [provider enforces it](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#providers).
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

- [Configuration](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/configuration/): every variable, and the fields of buckets, API keys and webhooks.
- [Storage](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/), [bucket events](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/bucket-events/) and
  [telemetry](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/telemetry/).
- [README](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/README.md#licenses): the licenses, and what the GPL asks for.
