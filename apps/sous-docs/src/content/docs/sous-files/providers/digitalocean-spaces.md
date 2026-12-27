---
title: DigitalOcean Spaces
description: Connect a DigitalOcean Space, with CORS and a lifecycle rule.
order: 6
---

> **Not tested with a real account yet.** This page follows the documentation of the provider.

```toml
[photos]
provider = "spaces"
bucket = "example-photos"
region = "fra1"
access_key_id = "..."
secret_access_key = "..."
```

The endpoint follows from the region: `https://<region>.digitaloceanspaces.com`.

A client can replace a file until its URL expires, even after the upload has completed. See [how to limit the damage](../../guides/storage/#without-create-only-uploads).

[Storage](../../guides/storage/#download-urls) says which headers a download URL can replace at each provider.

## Permissions

Use a key with read, write, list and delete access to this bucket only. The commands below [need more rights](../../guides/storage/#permissions).

## Browser uploads

Save [`cors.json`](../../guides/storage/#browser-uploads), then:

```sh
aws s3api put-bucket-cors --bucket example-photos --cors-configuration file://cors.json \
  --endpoint-url https://<region>.digitaloceanspaces.com
```

## Unfinished uploads

Save [`lifecycle.json`](../../guides/storage/#unfinished-uploads), then:

```sh
aws s3api put-bucket-lifecycle-configuration --bucket example-photos \
  --lifecycle-configuration file://lifecycle.json \
  --endpoint-url https://<region>.digitaloceanspaces.com
```

## Bucket events

DigitalOcean documents none for Spaces. [Ask for a check](../../reference/api/#ask-for-a-check) when a client has sent its file. Otherwise the scheduled checks find it, only later.
