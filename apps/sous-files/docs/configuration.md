# Configuration

Every setting is an environment variable. Each also has a `_FILE` form that names a file holding the value, for example `SOUS_FILES_WEBHOOK_SECRETS_FILE=/run/secrets/webhook`. Setting both forms is an error.

An invalid configuration stops startup with a list of the problems. Unknown `SOUS_FILES_` variables are logged and ignored, so an older version still starts during a rollback. Nodes that share a database need the same buckets, API keys, recipes and webhook settings.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_FILES_DATABASE_PATH` | required, `/data/sous-files.db` in the image | Absolute path of the [database](#database) file, which is created when it is missing |
| `SOUS_FILES_BUCKETS` | required | [Buckets](#buckets), in TOML |
| `SOUS_FILES_API_KEYS` | required | [API keys](#api-keys), in TOML |
| `SOUS_FILES_WEBHOOK_URL` | required | Where [events](webhooks.md) are sent |
| `SOUS_FILES_WEBHOOK_SECRETS` | required | Signing secrets such as `whsec_…`, separated by spaces, the current one first |
| `SOUS_FILES_RECIPES` | none | [Recipes](processing.md#recipes), in TOML. Without them nothing is processed |
| `SOUS_FILES_ROLE` | `all` | What the node does: `all`, `api` or `processing`. See [Roles](#roles) |
| `SOUS_FILES_LISTEN_ADDR` | `0.0.0.0:8080` | Address of the HTTP server |
| `SOUS_FILES_UPLOAD_URL_LIFETIME_SECONDS` | `3600` | How long presigned URLs work, at most 7 days. All [parts](api.md#send-a-large-file-in-parts) of a large file must be sent in this time |
| `SOUS_FILES_UPLOAD_GRACE_SECONDS` | `3600` | How long to look for a file after its URL has expired |
| `SOUS_FILES_FIRST_CHECK_SECONDS` | `30` | Delay of the first scheduled check. Later delays double, up to 15 minutes |
| `SOUS_FILES_SCHEDULED_CHECKS_PER_SECOND` | `50` | Scheduled checks a node starts per second for each bucket. Requested checks, and the first deletion of a rejected file, are not limited |
| `SOUS_FILES_MAX_CONCURRENT_REQUESTS` | `1024` | Open API requests per node. More are answered with `503`. One API key can have half of them, and so can the senders of [bucket events](bucket-events.md) together. They get `429` beyond that |
| `SOUS_FILES_MAX_CONCURRENT_DELIVERIES` | `128` | Open requests per node to the [webhook endpoint](webhooks.md#answer) |
| `SOUS_FILES_IMAGE_JOBS` | `2` | [Jobs](processing.md#limits) that make images for which a node runs ffmpeg at the same time |
| `SOUS_FILES_IMAGE_TIMEOUT_SECONDS` | `120` | Time for each of these runs of ffmpeg |
| `SOUS_FILES_IMAGE_MEMORY_BYTES` | `2684354560` | Memory for each of them, at least 256 MiB |
| `SOUS_FILES_MAX_IMAGE_PIXELS` | `50000000` | The largest picture they accept, as width times height |
| `SOUS_FILES_VIDEO_JOBS` | `1` | [Jobs](processing.md#limits) that make video or audio for which a node runs ffmpeg at the same time |
| `SOUS_FILES_VIDEO_TIMEOUT_SECONDS` | `7200` | Time for each of these runs of ffmpeg |
| `SOUS_FILES_VIDEO_MEMORY_BYTES` | `4294967296` | Memory for each of them, at least 256 MiB |
| `SOUS_FILES_MAX_VIDEO_PIXELS` | `8912896` | The largest picture they accept, as width times height. The default is enough for 4K |
| `SOUS_FILES_MAX_VIDEO_SECONDS` | `3600` | The longest video or audio they accept |
| `SOUS_FILES_MAX_VIDEO_FRAME_RATE` | `60` | The most frames per second they accept |
| `SOUS_FILES_TEMP_DIR` | that of the system, `/tmp` in the image | Absolute path for the [temporary files](processing.md#temporary-disk) of jobs |
| `SOUS_FILES_LEASE_SECONDS` | `30` | How long after a crash another node takes over the work. Running work renews its lease |
| `SOUS_FILES_SHUTDOWN_TIMEOUT_SECONDS` | `30` | How long to finish open work after `SIGTERM` |
| `SOUS_FILES_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), such as `info,sous_files=debug` |
| `SOUS_FILES_OTEL_ENABLED` | `false` | Export [telemetry](telemetry.md), configured with the standard `OTEL_` variables |
| `SOUS_FILES_OTEL_HEADERS` | none | Headers for the collector, such as `authorization=Bearer%20abc` |

## Network

A node speaks plain HTTP/1.1. API keys and presigned URLs cross that connection, so put a reverse proxy with TLS in front of it unless the network is private. A proxy that buffers requests also protects a node from clients that hold connections open: it accepts 4096 of them, and closes one that sends no complete request for 75 seconds or reads nothing for 30 seconds. While all 4096 are taken, health probes get no answer either, so let the proxy limit the connections of each client. Keep idle connections of the proxy open for less than 75 seconds.

## Database

The database is one SQLite file. It must be on a local disk, never on a network file system, because SQLite's locking is unreliable there. It runs with WAL and `synchronous=FULL`, so an acknowledged write survives a power loss. It uses the files `<name>-wal` and `<name>-shm` next to it.

Several nodes on one machine can share the file, for example in containers with the same volume. They share the work, take over from each other after a crash, and may start together. Do not pause one of them, for example with `docker pause`: it can hold the lock for writing, and the others then answer `503` until it continues. Nodes on several machines cannot share a database.

A new database is readable only by the user who runs the node. The mode of an existing file stays as it is.

To back the file up while nodes run, use `sqlite3 /data/sous-files.db ".backup /backup/sous-files.db"`. A plain copy can be incomplete. The image does not contain `sqlite3`, so run it on the host or in another container with the same volume, as the same user or as root. Set `umask 077` first, so that nobody else can read the copy.

## Roles

| `SOUS_FILES_ROLE` | API | Checks and webhooks | Jobs |
| --- | --- | --- | --- |
| `all` | yes | yes | yes |
| `api` | yes | yes | no |
| `processing` | only health probes | no | yes |

Separate roles let you limit the processor and memory of the container that runs jobs, so that conversions do not slow down the API. The nodes still share one [database](#database), so they run on one machine. Without a node that runs jobs, all jobs wait.

Give every node the same variables except this one. All required variables are required for every role.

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
| `access_key_id`, `secret_access_key` | required | Credentials that reach only this bucket. For Azure, the name of the storage account and one of its [account keys](storage.md#account-key-of-azure) |
| `region`, `endpoint` | [by provider](storage.md#providers) | Where the provider is. Azure has no `region` |
| `public_endpoint` | `endpoint` | Where clients reach it, when that is another address |
| `max_file_bytes` | 5 GiB | The largest file an upload may promise, up to 5,368,709,120,000 bytes (1000 × 5 GiB). Files above 5 GiB must be [sent in parts](api.md#send-a-large-file-in-parts). For Azure, both limits count 4000 MiB instead of 5 GiB |
| `content_types` | all | Accepted types, such as `image/png` or `image/*` |
| `keep_rejected` | `false` | Keep files that fail verification instead of deleting them |
| `event_token_sha256` | none | SHA-256 of the event token, in hexadecimal. Turns on [bucket events](bucket-events.md) |

[Storage](storage.md) has an example for each kind of provider, and the CORS rule, the permissions and the lifecycle rule a bucket needs.

An alias must stay configured while uploads use it: their checks and jobs wait until it is back, and a node warns about them when it starts. Two aliases cannot share one bucket. To give clients different rights in it, use API keys with different prefixes.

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

Only the hash is configured, so a leaked configuration does not reveal the secret. The hash is fast to compute, so the secret must be random rather than chosen. This stores one in `secrets/api-key` for your backend, and prints the hash for the configuration:

```sh
mkdir -p secrets && chmod 700 secrets && echo '*' > secrets/.gitignore
openssl rand -hex 32 | tr -d '\n' > secrets/api-key
openssl dgst -sha256 -r < secrets/api-key | cut -d' ' -f1
```

To replace a secret without an interruption, add a second API key, with its secret in another file, and move your backend to it. Uploads belong to the API key that created them, so keep the old one until its uploads have ended. If the secret leaked, replace the hash of the same API key instead, and restart all nodes. An API key that loses a bucket or a prefix can create no more uploads there, but can still read, check, retry and redeliver its old ones.

## Stopping a node

After `SIGTERM` a node takes no more work, finishes what fits in `SOUS_FILES_SHUTDOWN_TIMEOUT_SECONDS`, and hands the rest back for another node or the next start. Handing back, closing the database and exporting the last telemetry can take 15 more seconds. Give the container that much time: Docker kills it after 10 seconds by default.

```yaml
stop_grace_period: 45s # Docker Compose
terminationGracePeriodSeconds: 45 # Kubernetes
```
