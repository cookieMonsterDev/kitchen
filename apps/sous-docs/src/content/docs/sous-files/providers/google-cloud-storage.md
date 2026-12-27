---
title: Google Cloud Storage
description: Connect a Google Cloud Storage bucket, with an HMAC key, CORS, lifecycle rule and events.
order: 3
---

> **Not tested with a real account yet.** This page follows the documentation of the provider.

Create an [HMAC key](https://cloud.google.com/storage/docs/authentication/hmackeys) of a service account:

```toml
[photos]
provider = "gcs"
bucket = "example-photos"
access_key_id = "GOOG1E..."
secret_access_key = "..."
```

Google Cloud Storage has no SHA-256. To verify a [promised checksum](../../reference/api/#create-an-upload), sous-files downloads the file once.

[Storage](../../guides/storage/#download-urls) says which headers a download URL can replace at each provider.

## Permissions

Give the service account the role `roles/storage.objectUser` on the bucket.

## Browser uploads

Save this as `cors.json`:

```json
[
  {
    "origin": ["https://app.example.com"],
    "method": ["PUT"],
    "responseHeader": ["content-type", "x-goog-if-generation-match", "x-goog-content-length-range"],
    "maxAgeSeconds": 3600
  }
]
```

```sh
gcloud storage buckets update gs://example-photos --cors-file=cors.json
```

## Unfinished uploads

Save this as `lifecycle.json`. Its number of days must be [long enough](../../guides/storage/#unfinished-uploads):

```json
{
  "rule": [
    {
      "action": { "type": "AbortIncompleteMultipartUpload" },
      "condition": { "age": 2 }
    }
  ]
}
```

```sh
gcloud storage buckets update gs://example-photos --lifecycle-file=lifecycle.json
```

## Files in parts

- Joining the parts can replace a file that something else stored at the key after the upload was created.
- Google documents the header that limits the size of a `PUT` only for a whole file. If a part ignores it, a client can send up to 5 GiB for each part, and sous-files finds that only when the parts are joined or the upload expires.

## Bucket events

First [create the token](../../guides/bucket-events/#turn-them-on), which the examples use as `$token` or `<token>`.

The first command also creates the Pub/Sub topic:

```sh
gcloud storage buckets notifications create gs://example-photos \
  --topic=example-photos --event-types=OBJECT_FINALIZE
gcloud pubsub subscriptions create example-photos --topic=example-photos \
  --push-endpoint="https://files.example.com/v1/bucket-events/photos?token=$token"
```

The service agent of Cloud Storage needs the role `roles/pubsub.publisher` on the topic. Leave payload unwrapping off: it removes the attributes from which sous-files reads the name of the file.
