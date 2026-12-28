---
title: Configuration
description: Every environment variable, and the fields of buckets, API keys and webhooks.
order: 2
---

Every setting is an environment variable. Each also has a `_FILE` form that names a file holding the value, for example `SOUS_FILES_WEBHOOK_SECRETS_FILE=/run/secrets/webhook`. Setting both forms is an error.

An invalid configuration stops startup with a list of the problems. Unknown `SOUS_FILES_` variables are logged and ignored, so an older version still starts during a rollback. Nodes that share a database need the same buckets, API keys, recipes and webhook settings.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_FILES_DATABASE_PATH` | required without a URL, `/data/sous-files.db` in the image | Absolute path of the [SQLite](#sqlite) file, which is created when it is missing |
| `SOUS_FILES_DATABASE_URL` | none | URL of a [PostgreSQL](#postgresql) database, such as `postgres://user:password@host/database`. The path is then ignored |
| `SOUS_FILES_BUCKETS` | required | [Buckets](#buckets), in TOML |
| `SOUS_FILES_API_KEYS` | required | [API keys](#api-keys), in TOML |
| `SOUS_FILES_WEBHOOK_URL` | [usually required](#webhooks) | Where [events](../../guides/webhooks/) are sent, unless the API key names another webhook |
| `SOUS_FILES_WEBHOOK_SECRETS` | [usually required](#webhooks) | Signing secrets such as `whsec_…`, separated by spaces, the current one first |
| `SOUS_FILES_WEBHOOKS` | none | More [webhooks](#webhooks), which API keys can name, in TOML |
| `SOUS_FILES_RECIPES` | none | [Recipes](../../guides/processing/#recipes), in TOML. Without them nothing is processed |
| `SOUS_FILES_ROLE` | `all` | What the node does: `all`, `api` or `processing`. See [Roles](#roles) |
| `SOUS_FILES_LISTEN_ADDR` | `0.0.0.0:8080` | Address of the HTTP server |
| `SOUS_FILES_UPLOAD_URL_LIFETIME_SECONDS` | `3600` | How long the presigned URLs of an upload work, at most 7 days. All [parts](../api/#send-a-large-file-in-parts) of a large file must be sent in this time |
| `SOUS_FILES_MAX_DOWNLOAD_URL_LIFETIME_SECONDS` | `3600` | The longest lifetime that a request for a [download URL](../api/#download-a-file) may ask for, at most 7 days |
| `SOUS_FILES_UPLOAD_GRACE_SECONDS` | `3600` | How long to look for a file after its URL has expired. The file of a rejected or deleted upload is deleted once more after that |
| `SOUS_FILES_FIRST_CHECK_SECONDS` | `30` | Delay of the first scheduled check. Later delays double, up to 15 minutes |
| `SOUS_FILES_SCHEDULED_CHECKS_PER_SECOND` | `50` | Scheduled checks a node starts per second for each bucket. Requested checks, and the first deletion of a rejected or cancelled file, are not limited |
| `SOUS_FILES_EVENT_RETENTION_DAYS` | none | Days after which delivered and failed events are deleted, 7 to 36500. See [Retention](#retention) |
| `SOUS_FILES_FAILED_UPLOAD_RETENTION_DAYS` | none | The same for the records of `expired` and `rejected` uploads |
| `SOUS_FILES_COMPLETED_UPLOAD_RETENTION_DAYS` | none | The same for the records of `completed` uploads, whose files stay in the bucket. You can then no longer download, process or delete them through sous-files |
| `SOUS_FILES_MAX_CONCURRENT_REQUESTS` | `1024` | Open API requests per node. More are answered with `503`. One API key can have half of them, and so can the senders of [bucket events](../../guides/bucket-events/) together. They get `429` beyond that |
| `SOUS_FILES_MAX_CONCURRENT_DELIVERIES` | `128` | Open requests per node to [each webhook](../../guides/webhooks/#answer) |
| `SOUS_FILES_IMAGE_JOBS` | `2` | [Jobs](../../guides/processing/#limits) that make images, or only examine a file, for which a node runs ffmpeg at the same time |
| `SOUS_FILES_IMAGE_TIMEOUT_SECONDS` | `120` | Time for each of these runs of ffmpeg |
| `SOUS_FILES_IMAGE_MEMORY_BYTES` | `4294967296` | Memory for each of them, at least 256 MiB |
| `SOUS_FILES_MAX_IMAGE_PIXELS` | `50000000` | The largest picture they accept, as width times height. For a video or audio file, a [`probe`](../../guides/processing/#only-examine-files) has the three `MAX_VIDEO` limits below instead |
| `SOUS_FILES_VIDEO_JOBS` | `1` | [Jobs](../../guides/processing/#limits) that make video or audio for which a node runs ffmpeg at the same time |
| `SOUS_FILES_VIDEO_TIMEOUT_SECONDS` | `7200` | Time for each of these runs of ffmpeg |
| `SOUS_FILES_VIDEO_MEMORY_BYTES` | `4294967296` | Memory for each of them, at least 256 MiB |
| `SOUS_FILES_MAX_VIDEO_PIXELS` | `8912896` | The largest picture they accept, as width times height. The default is enough for 4K |
| `SOUS_FILES_MAX_VIDEO_SECONDS` | `3600` | The longest video or audio they accept |
| `SOUS_FILES_MAX_VIDEO_FRAME_RATE` | `60` | The most frames per second they accept |
| `SOUS_FILES_TEMP_DIR` | that of the system, `/tmp` in the image | Absolute path for the [temporary files](../../guides/processing/#temporary-disk) of jobs |
| `SOUS_FILES_LEASE_SECONDS` | `30` | How long after a crash another node takes over the work. Running work renews its lease |
| `SOUS_FILES_SHUTDOWN_TIMEOUT_SECONDS` | `30` | How long to finish open work after `SIGTERM` |
| `SOUS_FILES_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), such as `info,sous_files=debug` |
| `SOUS_FILES_OTEL_ENABLED` | `false` | Export [telemetry](../../guides/telemetry/), configured with the standard `OTEL_` variables |
| `SOUS_FILES_OTEL_HEADERS` | none | Headers for the collector, such as `authorization=Bearer%20abc` |

## Network

A node speaks plain HTTP/1.1. API keys and presigned URLs cross that connection, so put a reverse proxy with TLS in front of it unless the network is private. A proxy that buffers requests also protects a node from clients that hold connections open: it accepts 4096 of them, and closes one that sends no complete request for 75 seconds or reads nothing for 30 seconds. While all 4096 are taken, health probes get no answer either, so let the proxy limit the connections of each client. Keep idle connections of the proxy open for less than 75 seconds. The hosting guide has an [example for nginx](../../guides/hosting/#put-a-reverse-proxy-in-front-of-it).

The servers that a node talks to must accept HTTP/1.1 too: the buckets, the webhook endpoints and the receiver of telemetry. Nearly all do, also next to HTTP/2.

## Database

Nodes that share a database [share the work](../../guides/hosting/#run-several-nodes) and may start together.

### SQLite

The database is one file. It must be on a local disk, never on a network file system, because SQLite's locking is unreliable there. It runs with WAL and `synchronous=FULL`, so an acknowledged write survives a power loss. It uses the files `<name>-wal` and `<name>-shm` next to it.

Several nodes on one machine can share the file, for example in containers with the same volume. Do not pause one of them, for example with `docker pause`: it can hold the lock for writing, and the others then answer `503` until it continues. Nodes on several machines cannot share a file.

A new database is readable only by the user who runs the node. The mode of an existing file stays as it is.

A plain copy of the file can be incomplete. See how to [back it up](../../guides/hosting/#back-up-the-database).

### PostgreSQL

Nodes on [several machines](../../guides/hosting/#use-several-machines) need PostgreSQL. A node creates its tables in the first schema of the user's search path, which is usually `public`. The URL can have these parameters, and no others:

| Parameter | Meaning |
| --- | --- |
| `sslmode` | `verify-full` encrypts and checks the certificate and the name of the server, `verify-ca` only the certificate. `require` encrypts without a check, and the default, `prefer`, only if the server supports it |
| `sslrootcert` | File with the certificates of the authorities to trust, in addition to the public ones |
| `sslcert`, `sslkey` | Files with the certificate and key of the client |

While the server does not answer, a running node answers `503` and is not ready. It goes on by itself afterwards. A node that starts meanwhile stops with an error, so let Docker or your orchestrator start it again.

## Roles

| `SOUS_FILES_ROLE` | API | Checks, deletions, webhooks and [retention](#retention) | Jobs |
| --- | --- | --- | --- |
| `all` | yes | yes | yes |
| `api` | yes | yes | no |
| `processing` | only health probes | no | yes |

Separate roles let you limit the processor and memory of the container that runs jobs, so that conversions do not slow down the API. The nodes still share one [database](#database). Without a node that runs jobs, all jobs wait.

Give every node the same variables except this one. All required variables are required for every role.

## Retention

By default, sous-files keeps every record forever. Each of the three `RETENTION_DAYS` variables deletes one kind of old record. They delete rows of the database, never files in a bucket.

| Variable | What goes | What clients notice |
| --- | --- | --- |
| `SOUS_FILES_EVENT_RETENTION_DAYS` | Events that are `delivered` or `failed` | The events are missing from the lists and from their upload, and cannot be [redelivered](../api/#redeliver-an-event) |
| `SOUS_FILES_FAILED_UPLOAD_RETENTION_DAYS` | Uploads that are `expired` or `rejected`, with their events | The uploads answer `404`. Their `Idempotency-Key` is free, so the same request creates a new upload, or answers `409 key_taken` if a later upload has the key in the bucket |
| `SOUS_FILES_COMPLETED_UPLOAD_RETENTION_DAYS` | `completed` uploads with their jobs, events and requests to process them, also after their files were [deleted](../api/#delete-an-upload) | The uploads answer `404`, so nobody can get a download URL, process the file or delete it through sous-files. Their `Idempotency-Key` is free, but their key in the bucket stays taken: the same request answers `409 key_taken` |

The days count from the last thing that happened: for an event from its creation, also when it was redelivered later, and for an upload from the latest of its end, the end of its grace period, the request to delete it, the end of its last job and its last event. An upload takes its events with it, even if events have a longer period or none.

These records stay, whatever the settings:

- Uploads that are `pending`, or that have a check, a job, a deletion or an event which is not finished. Events that are not delivered yet.
- `rejected` uploads whose file the bucket kept because of [`keep_rejected`](#buckets), until you [delete them](../api/#delete-an-upload). Only their record says whose file that is. Uploads that were rejected by a version without that endpoint are an exception: their record [does not know about the file](../api/#delete-an-upload), so it is deleted.
- The bucket and key of each `completed` upload, without anything else about it.

The shortest period is 7 days, because an event is sent for [about 3 days](../../guides/webhooks/#retries). Give all nodes the same values. A node of the role `processing` deletes nothing. The search for old records runs once a day, so one can stay a day longer than its period, and a change of a value can take a day to have an effect. The hosting guide explains [how much space this frees](../../guides/hosting/#limit-the-size-of-the-database).

**A wrong clock deletes records too early.** If the clock of a node is a month ahead, all records seem to be a month older to it, and what is deleted cannot be brought back. Uploads and events that have not ended stay all the same. Keep the clocks synchronized with NTP before you set a period.

## Buckets

One table for each bucket. Its name is the alias that requests use, so clients never see the real bucket name.

```toml
[photos]
provider = "aws"
bucket = "example-photos"
region = "eu-central-1"
access_key_id = "AKIA..."
secret_access_key = "..."
max_file_bytes = 20_000_000
content_types = ["image/*", "application/pdf"]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `provider` | required | `aws`, `r2`, `b2`, `spaces`, `wasabi`, `seaweedfs`, `garage`, `ceph`, `gcs` or `azure` |
| `bucket` | required | Name of the bucket at the provider, or of the container at Azure |
| `access_key_id`, `secret_access_key` | required | Credentials that reach only this bucket. For Azure, the name of the storage account and one of its [account keys](../../providers/azure-blob-storage/#account-key) |
| `region`, `endpoint` | [by provider](../../guides/storage/#providers) | Where the provider is. Azure has no `region` |
| `public_endpoint` | `endpoint` | Where clients reach it, when that is another address |
| `max_file_bytes` | 5 GiB | The largest file an upload may promise, up to 5,368,709,120,000 bytes (1000 × 5 GiB). Files above 5 GiB must be [sent in parts](../api/#send-a-large-file-in-parts). For Azure, both limits count 4000 MiB instead of 5 GiB |
| `content_types` | all | Accepted types, such as `image/png` or `image/*` |
| `keep_rejected` | `false` | Keep files that fail verification instead of deleting them, until you [delete the upload](../api/#delete-an-upload) |
| `event_token_sha256` | none | SHA-256 of the event token, in hexadecimal. Turns on [bucket events](../../guides/bucket-events/) |

The page of each [storage provider](../../guides/storage/#providers) has an example, and the permissions, the CORS rule and the lifecycle rule that the bucket needs.

An alias must stay configured while uploads use it: their checks, jobs and deletions wait until it is back, and a node warns about them when it starts. Two aliases cannot share one bucket. To give clients different rights in it, use API keys with different prefixes.

`image/*` includes SVG, which can contain scripts. If you serve files from the domain of your app, list the types you need instead.

## API keys

One table for each API key. Its name identifies the key and is stored with its uploads, so it must not change when you replace the secret.

```toml
[web]
secret_sha256 = "<64 hexadecimal digits>"
buckets = ["photos"]
key_prefixes = ["users/"]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `secret_sha256` | required | SHA-256 of the secret, in hexadecimal |
| `buckets` | required | Aliases of the buckets it may use |
| `key_prefixes` | all keys | Prefixes, one of which every bucket key must start with. End them with `/` |
| `requests_per_second` | `100` | Request rate at each node, so several nodes allow the sum. A burst of one second is accepted |
| `max_waiting_uploads` | `10000` | Uploads that may be `pending` at the same time, across all nodes |
| `max_waiting_uploads_per_owner` | `100` | The same for each `owner` |
| `webhook` | the default webhook | Name of the [webhook](#webhooks) that gets the events of its uploads |

Only the hash is configured, so a leaked configuration does not reveal the secret. The hash is fast to compute, so the secret must be random rather than chosen. The hosting guide has the [commands](../../guides/hosting/#create-the-secrets) for both.

To replace a secret without an interruption, add a second API key, with its secret in another file and the same `webhook`, and move your backend to it. Uploads belong to the API key that created them, so keep the old one until its uploads have ended and [their events are delivered](../../guides/webhooks/#change-the-configuration). If the secret leaked, replace the hash of the same API key instead, and restart all nodes. An API key that loses a bucket or a prefix can create no more uploads there, but can still read, check, retry, redeliver and delete its old ones. It gets no more [download URLs](../api/#download-a-file) for them, and can no longer [process](../api/#process-a-file-again) them.

## Webhooks

`SOUS_FILES_WEBHOOK_URL` and `SOUS_FILES_WEBHOOK_SECRETS` are the default webhook. It gets the events of every API key without a `webhook`. Set both, or neither if every API key names a webhook.

`SOUS_FILES_WEBHOOKS` has one table for each further webhook. Its name is what the `webhook` of an [API key](#api-keys) refers to. The table contains secrets, so use the `_FILE` form.

```toml
[users]
url = "https://users.internal/webhooks/sous-files"
secrets = ["whsec_..."]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `url` | required | Where the events are sent |
| `secrets` | required | List of signing secrets, the current one first |

A webhook that no API key names is allowed. The guide shows how [several services](../../guides/webhooks/#several-services) share one deployment, and what to do before you add the first table.

## Stopping a node

After `SIGTERM` a node takes no more work, finishes what fits in `SOUS_FILES_SHUTDOWN_TIMEOUT_SECONDS`, and hands the rest back for another node or the next start. Handing back, closing the database and exporting the last telemetry can take 15 more seconds. Give the container that much time: Docker kills it after 10 seconds by default.

```yaml
stop_grace_period: 45s # Docker Compose
terminationGracePeriodSeconds: 45 # Kubernetes
```
