---
title: Cloudflare R2
description: Connect a Cloudflare R2 bucket, with CORS, unfinished uploads and events.
order: 2
---

> **Not tested with a real account yet.** This page follows the documentation of the provider.

```toml
[photos]
provider = "r2"
bucket = "example-photos"
endpoint = "https://<account-id>.r2.cloudflarestorage.com"
access_key_id = "..."
secret_access_key = "..."
```

The endpoint is in the settings of the bucket.

[Storage](../../guides/storage/#download-urls) says which headers a download URL can replace at each provider.

## Permissions

Use a key with read, write, list and delete access to this bucket only. The commands below [need more rights](../../guides/storage/#permissions).

## Browser uploads

Save [`cors.json`](../../guides/storage/#browser-uploads), then:

```sh
aws s3api put-bucket-cors --bucket example-photos --cors-configuration file://cors.json \
  --endpoint-url "https://<account-id>.r2.cloudflarestorage.com"
```

The settings page of the bucket takes only the list inside `CORSRules`.

## Unfinished uploads

R2 deletes them after 7 days, unless you change the lifecycle rule of the bucket.

## Bucket events

First [create the token](../../guides/bucket-events/#turn-them-on), which the examples use as `$token` or `<token>`.

R2 puts its events into a queue. A small Worker sends them on. In a new directory, save this as `worker.js`:

```js
export default {
  async queue(batch, env) {
    const response = await fetch(env.URL, {
      method: "POST",
      headers: { authorization: `Bearer ${env.TOKEN}` },
      body: JSON.stringify(batch.messages.map((message) => message.body)),
    });
    // The queue sends the batch again after an error.
    if (!response.ok) throw new Error(`sous-files answered ${response.status}`);
  },
};
```

And this as `wrangler.toml`:

```toml
name = "example-photos-events"
main = "worker.js"
compatibility_date = "2026-12-01"

[vars]
URL = "https://files.example.com/v1/bucket-events/photos"

[[queues.consumers]]
queue = "example-photos-events"
max_batch_timeout = 1 # seconds that an event waits for others
```

```sh
npx wrangler queues create example-photos-events
npx wrangler deploy
npx wrangler secret put TOKEN # asks for the token
npx wrangler r2 bucket notification create example-photos \
  --event-type object-create --queue example-photos-events
```
