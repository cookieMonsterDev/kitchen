---
title: Garage
description: Connect your own Garage server, with CORS and a lifecycle rule.
order: 9
---

Tested with Garage 2.6.0 on a local server.

```toml
[photos]
provider = "garage"
bucket = "photos"
endpoint = "http://garage:3900"
public_endpoint = "https://s3.example.com"
access_key_id = "..."
secret_access_key = "..."
```

Set [`public_endpoint`](../../guides/storage/#another-address-for-clients) only when clients reach the server under another address than sous-files. The region is `garage`, unless you set another one there and here.

- **Replaced files:** a client can replace a file until its URL expires, even after the upload has completed. See [how to limit the damage](../../guides/storage/#without-create-only-uploads).
- **Files in parts:** another `PUT` or `DELETE` of the key ends the multipart upload, and joining the parts can replace a file that something else stored at the key.

## Permissions

Use a key with read, write, list and delete access to this bucket only. The commands below [need more rights](../../guides/storage/#permissions), which at Garage is the permission `owner`.

## Browser uploads

Save [`cors.json`](../../guides/storage/#browser-uploads), then:

```sh
aws s3api put-bucket-cors --bucket photos --cors-configuration file://cors.json \
  --endpoint-url https://s3.example.com
```

## Unfinished uploads

Save [`lifecycle.json`](../../guides/storage/#unfinished-uploads), then:

```sh
aws s3api put-bucket-lifecycle-configuration --bucket photos \
  --lifecycle-configuration file://lifecycle.json \
  --endpoint-url https://s3.example.com
```

## Bucket events

Garage has none. [Ask for a check](../../reference/api/#ask-for-a-check) when a client has sent its file. Otherwise the scheduled checks find it, only later.
