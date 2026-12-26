---
title: SeaweedFS
description: Connect your own SeaweedFS server, with CORS, cleanup and events.
order: 8
---

Tested with SeaweedFS 4.59 on a local server.

```toml
[photos]
provider = "seaweedfs"
bucket = "photos"
endpoint = "http://seaweedfs:8333"
public_endpoint = "https://s3.example.com"
access_key_id = "..."
secret_access_key = "..."
```

Set [`public_endpoint`](../../guides/storage/#another-address-for-clients) only when clients reach the server under another address than sous-files.

SeaweedFS can pause parallel uploads for about a second while it adds a volume. A job that stores its outputs then takes that much longer.

## Permissions

Use a key with read, write, list and delete access to this bucket only. The commands below [need more rights](../../guides/storage/#permissions).

## Browser uploads

Save [`cors.json`](../../guides/storage/#browser-uploads), then:

```sh
aws s3api put-bucket-cors --bucket photos --cors-configuration file://cors.json \
  --endpoint-url https://s3.example.com
```

## Unfinished uploads

Run `s3.clean.uploads -timeAgo=48h` in `weed shell` from time to time. The time must be [long enough](../../guides/storage/#unfinished-uploads).

## Bucket events

First [create the token](../../guides/bucket-events/#turn-them-on), which the examples use as `$token` or `<token>`.

The filer reads `/etc/seaweedfs/notification.toml` when it starts:

```toml
[notification.webhook]
enabled = true
endpoint = "https://files.example.com/v1/bucket-events/photos"
bearer_token = "<token>"
event_types = ["create", "update"]
path_prefixes = ["/buckets/photos/"]
```

For further buckets, add a section such as `[notification.webhook.videos]` with the same fields for each.
