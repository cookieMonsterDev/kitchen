# sous-files

A self-hosted server that replaces the cloud functions apps use to confirm bucket uploads. It issues presigned URLs, detects and verifies the uploaded files, processes them with ffmpeg, and reports to your API through webhooks.

> **Status:** complete, but not yet used in production. Most [storage providers](docs/storage.md#providers) are not tested with a real account.

- [API](docs/api.md)
- [Webhooks](docs/webhooks.md)
- [Processing: recipes, thumbnails, conversion and streaming](docs/processing.md)
- [Configuration](docs/configuration.md)
- [Storage providers, CORS and permissions](docs/storage.md)
- [Bucket events](docs/bucket-events.md)
- [Telemetry](docs/telemetry.md)
- [Performance](docs/performance.md)
- [Design decisions](docs/decisions.md)
- [Glossary](GLOSSARY.md)

## How it works

1. Your backend [creates an upload](docs/api.md#create-an-upload), with the ID of its own record of the file, and passes the presigned URL to the browser or app.
2. The client sends the file directly to your bucket.
3. sous-files finds the file, after your backend or the [bucket](docs/bucket-events.md) reported it or by itself. It verifies the file, and tells your API with a [webhook](docs/webhooks.md), which names your record.
4. If you configured a [recipe](docs/processing.md), sous-files makes thumbnails, converts the file or prepares it for streaming, stores these outputs next to the file in your bucket, and sends another webhook.

## Run it

This needs Docker for a local bucket. From the repository root:

```sh
docker compose -f apps/sous-files/compose.test.yaml up --detach --wait seaweedfs

export SOUS_FILES_DATABASE_PATH=/tmp/sous-files.db
export SOUS_FILES_WEBHOOK_URL=http://localhost:3000/webhooks
export SOUS_FILES_WEBHOOK_SECRETS="whsec_$(openssl rand -base64 32)"
export SOUS_FILES_BUCKETS='
  [photos]
  provider = "seaweedfs"
  bucket = "files"
  endpoint = "http://127.0.0.1:58333"
  access_key_id = "test-access"
  secret_access_key = "test-secret"
'
export SOUS_FILES_API_KEYS="
  [web]
  secret_sha256 = '$(printf local-secret | openssl dgst -sha256 -r | cut -d' ' -f1)'
  buckets = ['photos']
"
cargo run -p sous-files
```

Then create an upload from another terminal:

```sh
curl http://localhost:8080/v1/uploads \
  -H 'Authorization: Bearer local-secret' \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: first' \
  -d '{"bucket":"photos","key":"ann/hello.txt","content_type":"text/plain","size":5,"owner":"ann"}'
```

For a server, build the image, which includes ffmpeg, and put the same settings into its environment. The database is a SQLite file in the volume `/data`, so no database server is needed:

```sh
docker build -f apps/sous-files/Dockerfile -t sous-files .
docker run -p 127.0.0.1:8080:8080 -v sous-files-data:/data --env-file sous-files.env sous-files
```

Put a reverse proxy with TLS in front of it, because API keys and presigned URLs are in the requests. An environment file cannot hold values of several lines. Mount the buckets, API keys and recipes as files and set `SOUS_FILES_BUCKETS_FILE`, `SOUS_FILES_API_KEYS_FILE` and `SOUS_FILES_RECIPES_FILE`.

The image runs as the non-root user `10001` and builds for `linux/amd64` and `linux/arm64`.

## Skills for coding agents

[`skills/`](skills) teaches coding agents to use sous-files in your app. Copy the folders into the skills of your agent, such as `.claude/skills/`. Each links to these docs, so an agent also needs access to this repository.

- [`sous-files`](skills/sous-files/SKILL.md): the rules for every task, and which skill to read next
- [`sous-files-uploads`](skills/sous-files-uploads/SKILL.md): request uploads, and receive and verify webhooks
- [`sous-files-recipes`](skills/sous-files-recipes/SKILL.md): thumbnails, conversion and HLS
- [`sous-files-hosting`](skills/sous-files-hosting/SKILL.md): Docker, buckets and several nodes

## Test it

```sh
cargo test -p sous-files                    # no services needed
apps/sous-files/scripts/test-e2e.sh         # also with real buckets
apps/sous-files/scripts/test-e2e.sh --image # the same against the Docker image
```

Some tests need the image: those of jobs and of the sandbox around ffmpeg, and that of a full disk. Others need the plain program. Each does nothing and passes in the other case, so run both. The script needs Docker. It starts the pinned services of [`compose.test.yaml`](compose.test.yaml) and removes them afterwards.

## Licenses

The source of sous-files is under the [MIT License](../../LICENSE).

The Docker image also contains ffmpeg, built with `--enable-gpl` and libx264. That ffmpeg build is under the [GNU GPL, version 2 or later](https://www.gnu.org/licenses/old-licenses/gpl-2.0.html); the license text is in the image at `/usr/share/doc/ffmpeg/COPYING.GPLv2`. sous-files runs it as a separate program and does not link to it.

If you distribute the image, the GPL requires you to offer the corresponding source of ffmpeg and of the GPL libraries in it. The [Dockerfile](Dockerfile) names the exact ffmpeg version, its source URL and its build options. The libraries are unmodified Debian packages, whose sources are at [snapshot.debian.org](https://snapshot.debian.org). Running the image on your own servers is not distribution.
