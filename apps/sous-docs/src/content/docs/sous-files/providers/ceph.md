---
title: Ceph
description: Connect a bucket of the Ceph Object Gateway, with CORS, a lifecycle rule and events.
order: 10
---

> **Not tested with a real server yet.** This page follows the documentation of Ceph.

```toml
[photos]
provider = "ceph"
bucket = "example-photos"
endpoint = "https://ceph.example.com"
access_key_id = "..."
secret_access_key = "..."
```

Set [`public_endpoint`](../../guides/storage/#another-address-for-clients) too when clients reach the server under another address than sous-files.

## Permissions

Use a key with read, write, list and delete access to this bucket only. The commands below [need more rights](../../guides/storage/#permissions).

## Browser uploads

Save [`cors.json`](../../guides/storage/#browser-uploads), then:

```sh
aws s3api put-bucket-cors --bucket example-photos --cors-configuration file://cors.json \
  --endpoint-url https://ceph.example.com
```

## Unfinished uploads

Save [`lifecycle.json`](../../guides/storage/#unfinished-uploads), then:

```sh
aws s3api put-bucket-lifecycle-configuration --bucket example-photos \
  --lifecycle-configuration file://lifecycle.json \
  --endpoint-url https://ceph.example.com
```

## Bucket events

First [create the token](../../guides/bucket-events/#turn-them-on), which the examples use as `$token` or `<token>`.

```sh
aws --endpoint-url https://ceph.example.com sns create-topic --name example-photos \
  --attributes "push-endpoint=https://files.example.com/v1/bucket-events/photos?token=$token,persistent=true"
```

`persistent` matters: without it, each upload waits until sous-files has answered. Then connect the bucket as [for Amazon S3](../amazon-s3/#bucket-events), with `--endpoint-url` and the ARN that this command prints. A policy is not needed when the bucket and the topic have the same owner.
