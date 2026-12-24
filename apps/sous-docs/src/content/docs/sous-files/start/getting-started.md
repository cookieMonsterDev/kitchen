---
title: Getting started
description: Run sous-files on your computer with a local bucket, and send a first file through it.
order: 2
---

This needs [Rust](https://rustup.rs), and Docker for a local bucket.

## Start the server

```sh
git clone https://github.com/cookieMonsterDev/kitchen.git
cd kitchen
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

`photos` is the alias that requests use for the bucket. [Configuration](../../reference/configuration/) has every setting.

## Create an upload

From another terminal:

```sh
curl http://localhost:8080/v1/uploads \
  -H 'Authorization: Bearer local-secret' \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: first' \
  -d '{"bucket":"photos","key":"ann/hello.txt","content_type":"text/plain","size":5,"owner":"ann"}'
```

The answer has the `id` of the upload, and in `request` the presigned URL and the headers to send with it.

## Send the file

In your app, the browser does this. The size and the headers must be those of the upload:

```sh
curl -X PUT '<request.url>' \
  -H 'Content-Type: text/plain' \
  -H 'If-None-Match: *' \
  -d hello
```

## Ask for a check

```sh
curl -X POST http://localhost:8080/v1/uploads/<id>/check \
  -H 'Authorization: Bearer local-secret'
```

The check runs in the background, so read the upload after a moment:

```sh
curl http://localhost:8080/v1/uploads/<id> \
  -H 'Authorization: Bearer local-secret'
```

Its `status` changes from `pending` to `completed`. Its `events` are still `pending`, because nothing answers at `http://localhost:3000/webhooks` yet.

## Clean up

Stop the server with Ctrl+C, then remove the bucket and the database:

```sh
docker compose -f apps/sous-files/compose.test.yaml down --volumes
rm /tmp/sous-files.db*
```

## Next steps

- [Receive webhooks](../../guides/webhooks/) in your backend, and [verify](../../guides/webhooks/#verify) them.
- [Connect your own bucket](../../guides/storage/#providers).
- [Make thumbnails and convert files](../../guides/processing/). This needs `ffmpeg` and `ffprobe`, which the Docker image includes.
- [Run it on a server](../../guides/hosting/).
