---
title: Backblaze B2
description: Connect a Backblaze B2 bucket, with CORS, lifecycle settings and events.
order: 5
---

> **Not tested with a real account yet.** This page follows the documentation of the provider.

```toml
[photos]
provider = "b2"
bucket = "example-photos"
region = "eu-central-003"
access_key_id = "..."
secret_access_key = "..."
```

The endpoint follows from the region: `https://s3.<region>.backblazeb2.com`.

- **Replaced files:** a client can replace a file until its URL expires, even after the upload has completed. See [how to limit the damage](../../guides/storage/#without-create-only-uploads).
- **SHA-256:** B2 does not list the header for `PutObject`, and a provider that rejects it would refuse every upload, so it is not sent. To verify a promised checksum, sous-files downloads the file once.
- **Files in parts:** the large files of B2 need at least two parts, so use `multipart` only above 16 MiB.

[Storage](../../guides/storage/#download-urls) says which headers a download URL can replace at each provider.

## Permissions

Use a key with read, write, list and delete access to this bucket only. The commands below [need more rights](../../guides/storage/#permissions).

## Browser uploads

Save [`cors.json`](../../guides/storage/#browser-uploads), then:

```sh
aws s3api put-bucket-cors --bucket example-photos --cors-configuration file://cors.json \
  --endpoint-url https://s3.<region>.backblazeb2.com
```

## Lifecycle

- **Unfinished uploads:** set `daysFromStartingToCancelingUnfinishedLargeFiles` in the lifecycle rules of the bucket. The number of days must be [long enough](../../guides/storage/#unfinished-uploads).
- **Old versions:** B2 keeps all versions by default. Choose "Keep only the last version of the file".

## Bucket events

First [create the token](../../guides/bucket-events/#turn-them-on), which the examples use as `$token` or `<token>`.

Backblaze turns event notifications on for an account on request. Then add a rule to the bucket, in its settings or with the API:

- event types: `b2:ObjectCreated:*`
- URL: `https://files.example.com/v1/bucket-events/photos`
- custom header: `Authorization` with the value `Bearer <token>`

A signing secret is not needed.
