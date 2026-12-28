---
title: Webhooks
description: The events that sous-files sends to your API, how to verify and answer them, and when they are sent again.
order: 2
---

sous-files tells your API what happened to uploads and their jobs by sending events to an endpoint of your backend. It follows [Standard Webhooks](https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md), so its libraries can verify every request.

Set the endpoint with `SOUS_FILES_WEBHOOK_URL` and the signing secret with `SOUS_FILES_WEBHOOK_SECRETS`. This is the default webhook. When [several services](#several-services) share sous-files, each can have a webhook of its own. Use `https` outside a private network: the signature protects an event from changes, not from being read. Create a secret in a file, which `SOUS_FILES_WEBHOOK_SECRETS_FILE` can name:

```sh
mkdir -p secrets && chmod 700 secrets && echo '*' > secrets/.gitignore
echo "whsec_$(openssl rand -base64 32)" > secrets/webhook
```

The folder keeps other users out. The file itself stays readable, because the Docker image runs as the user `10001`.

## Events

| Type | Sent when |
| --- | --- |
| `upload.completed` | The file is in the bucket and passed verification, also after an [import](../../reference/api/#import-a-file) |
| `upload.rejected` | A file arrived but differs from what the upload promised, or you [cancelled](../../reference/api/#delete-an-upload) the upload |
| `upload.expired` | No file, or not every part of it, arrived before the end of the grace period |
| `upload.deleted` | The file of a completed upload and all its outputs are gone, after you [deleted the upload](../../reference/api/#delete-an-upload) |
| `job.completed` | A [job](../processing/) stored its outputs |
| `job.failed` | A job failed and is not tried again by itself |
| `file.ready` | All jobs of the file have ended, whether they completed or failed. Without jobs this comes right after `upload.completed` |

An API that only needs the finished file can wait for `file.ready` and ignore the job events. After a [retried job](../../reference/api/#retry-a-job), its event and `file.ready` are sent again. The same happens when you [process the file again](../../reference/api/#process-a-file-again). `file.ready` then comes when no job of the upload is left to run, and has all of them, also those of earlier recipes. The IDs of its `jobs` tell whether it is about the new ones.

An upload can still complete after it expired, when its file is found later. This needs a [request for a check](../../reference/api/#ask-for-a-check) or a [bucket event](../bucket-events/), because an expired upload is no longer checked by itself. Treat `upload.expired` as "no file so far", and `upload.completed` as final until you delete the upload.

Jobs that a deletion ends send neither `job.failed` nor `file.ready`. Events that were recorded before the deletion are still sent, and can arrive after `upload.deleted`. None of them may undo it.

Answer `2xx` to types you do not know and ignore fields you do not know. Both may be added.

## Body

`upload.completed` describes the upload and its file:

```json
{
  "type": "upload.completed",
  "timestamp": "2026-12-23T09:31:12.345678Z",
  "data": {
    "upload": {
      "id": "upl_019b4a0c5d7e7c3a9f10b2d4e6f80123",
      "status": "completed",
      "bucket": "photos",
      "key": "users/42/cat.png",
      "owner": "user-42",
      "external_id": "7f3a",
      "recipe": "photo",
      "metadata": { "album": "pets" },
      "created_at": "2026-12-23T09:30:58.12Z"
    },
    "file": {
      "size": 48213,
      "content_type": "image/png",
      "checksum_sha256": "n4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=",
      "version": { "etag": "\"9f86d081884c7d65\"", "version_id": null },
      "media": null
    }
  }
}
```

- `timestamp` is when the event happened. The number of digits after the second varies, so compare it as a time, not as text.
- `external_id` is the ID of [your own record](../../reference/api/#link-it-to-your-own-record), or `null`. It, `metadata` and `owner` are what the upload was created with. An earlier try, and uploads of other API keys, can have the same `external_id`, so compare `upload.id` too.
- `recipe` is the [recipe](../processing/#recipes) that runs on the file, or `null`. After a request to process the file again, it is the one of that request.
- `checksum_sha256` is base64, or `null` when it is not known.
- `version` identifies the exact bytes that were verified. `version_id` is `null` in a bucket without versioning.
- `media` has the dimensions, duration and codecs of the file once a job has examined it, and is `null` before. If you need them but no other files, use a [`probe`](../processing/#only-examine-files).

`upload.rejected` has no file and gives the reason. `code` is for programs, `message` for people. The [API](../../reference/api/#read-an-upload) lists the codes:

```json
{
  "type": "upload.rejected",
  "timestamp": "2026-12-23T09:31:12.345678Z",
  "data": {
    "upload": { "id": "upl_019b4a0c5d7e7c3a9f10b2d4e6f80123", "status": "rejected", "…": "…" },
    "file": null,
    "rejection": { "code": "size_mismatch", "message": "the file has 12 bytes instead of 48213" }
  }
}
```

`upload.expired` has the same `upload` with the status `expired`, and `"file": null`. `upload.deleted` has the same body as `upload.completed`, with the file that was deleted.

### Job events

`job.completed` and `job.failed` add the `job` that ended:

```json
{
  "type": "job.completed",
  "timestamp": "2026-12-23T09:31:14.012345Z",
  "data": {
    "upload": { "id": "upl_019b4a0c5d7e7c3a9f10b2d4e6f80123", "status": "completed", "…": "…" },
    "file": {
      "size": 48213,
      "…": "…",
      "media": { "width": 1600, "height": 1200, "duration_seconds": null, "video_codec": null, "audio_codec": null }
    },
    "job": {
      "id": "job_019b4a0c94a87f10a2b4c6d8e0f21234",
      "name": "thumbnail",
      "kind": "thumbnail",
      "status": "completed",
      "attempts": 1,
      "outputs": [
        {
          "key": "users/42/cat.png.outputs/thumbnail/320.webp",
          "content_type": "image/webp",
          "size": 5120,
          "width": 320,
          "height": 240,
          "duration_seconds": null
        }
      ],
      "error": null,
      "finished_at": "2026-12-23T09:31:14.01Z"
    }
  }
}
```

A `probe` has `"outputs": []` also when it is `completed`: what it found out is in `file.media`.

A failed job has no outputs and gives the reason. [Processing](../processing/#failures) lists the codes:

```json
{
  "status": "failed",
  "attempts": 1,
  "outputs": [],
  "error": { "code": "limit_exceeded", "message": "…" }
}
```

`file.ready` has all jobs of the upload instead, in the order of the recipe. Jobs of a [later recipe](../../reference/api/#process-a-file-again) come after the others. The list is empty when there are none:

```json
{
  "type": "file.ready",
  "timestamp": "2026-12-23T09:31:14.012345Z",
  "data": {
    "upload": { "…": "…" },
    "file": { "…": "…" },
    "jobs": [
      { "name": "thumbnail", "status": "completed", "…": "…" },
      { "name": "web", "status": "failed", "…": "…" }
    ]
  }
}
```

The upload is `completed` even when jobs failed, so look at the `status` of each job.

## Headers

| Header | Value |
| --- | --- |
| `webhook-id` | ID of the event, the same for every try and redelivery |
| `webhook-timestamp` | Unix time of this try, in seconds |
| `webhook-signature` | One `v1,<base64>` for each configured secret, separated by spaces |
| `traceparent` | Trace of the request that created the upload, if it had one. With [telemetry](../telemetry/#traces-across-services), always present |
| `content-type` | `application/json` |
| `user-agent` | `sous-files/<version>` |

## Verify

Verify the body as you received it, before parsing. With the [`standardwebhooks`](https://www.npmjs.com/package/standardwebhooks) package:

```ts
import { Webhook } from "standardwebhooks";

const webhook = new Webhook(process.env.SOUS_FILES_WEBHOOK_SECRET!);

export async function POST(request: Request): Promise<Response> {
  const body = await request.text();
  let event;
  try {
    event = webhook.verify(body, Object.fromEntries(request.headers)) as { type: string; data: unknown };
  } catch {
    return new Response("invalid signature", { status: 400 });
  }
  await enqueueOnce(request.headers.get("webhook-id")!, event); // your own queue
  return new Response(null, { status: 204 });
}
```

There are [libraries for other languages](https://github.com/standard-webhooks/standard-webhooks/tree/main/libraries). To verify without one:

1. Reject the request if `webhook-timestamp` is more than 5 minutes away from now.
2. Decode the part of your secret after `whsec_` from base64. This is the key.
3. Join `webhook-id`, `webhook-timestamp` and the raw body with dots: `<id>.<timestamp>.<body>`.
4. Compute its HMAC-SHA256 with the key and encode it in base64.
5. Accept the request if any signature in `webhook-signature` equals `v1,<result>`. Compare in constant time.

## Answer

Answer with any `2xx` status within 15 seconds. Store the event and do slow work afterwards. The body of the answer is ignored.

Everything else is a failed try: another status, a timeout, a connection error, or a redirect, which is never followed.

- **Expect duplicates.** Every event is delivered at least once. An event is repeated when your answer gets lost, for example. Remember each `webhook-id` you handled, ideally in the same transaction as its effect, and answer `2xx` to one you know.
- **Expect any order.** Events are sent [in parallel](../../reference/configuration/) and retried separately, so `file.ready` can arrive before `upload.completed`. Decide by `data.upload.status`, not by arrival. The exception is `upload.deleted`, whose status is `completed`: decide by its `type`, and let no other event of that upload undo it. Of two `file.ready` events for one upload, the one with the later `timestamp` counts.

Each node sends up to [`SOUS_FILES_MAX_CONCURRENT_DELIVERIES`](../../reference/configuration/) events at once to each webhook. An endpoint that cannot answer that many within 15 seconds handles events whose try has already failed, and gets them again. The events then show `timeout` as their last error although you have handled them. Lower the setting in this case, or raise it when many files arrive and [your endpoint is slow but can answer more at once](../../reference/performance/#limits).

## Retries

A failed event is sent again after about 5 seconds. The wait then doubles up to 6 hours, with 10% of random variation. After 24 tries, which take about 3 days, the event is `failed` and is not sent again by itself.

With a `429` or `503` answer you can send `Retry-After`, in seconds or as a date. It is honoured when it is longer than the planned wait, up to 6 hours.

`GET /v1/uploads/{id}` lists the events of an upload with their status, tries and last error, and [`GET /v1/events?status=failed`](../../reference/api/#list-uploads-jobs-and-events) all events whose tries have ended.

## Redelivery

[Ask for a redelivery](../../reference/api/#redeliver-an-event) to send an event again, whether it failed or was delivered. It keeps its `webhook-id` and body.

After your endpoint was down for longer than the retries last, list the events with `status=failed` and ask for a redelivery of each. They disappear from the list as you do so.

Events can be redelivered forever, unless [`SOUS_FILES_EVENT_RETENTION_DAYS`](../../reference/configuration/#retention) is set. A failed event then goes after the same period as a delivered one, counted from its creation, which a redelivery does not change. The shortest period, 7 days, leaves about 4 days after the last try. An event also goes with its upload, so if uploads have a shorter period, that one counts.

## Several services

Services that share one deployment can each have their own [API key](../../reference/configuration/#api-keys) and their own webhook. Each then gets only the events of its own uploads, signed only with its own secrets. Name the webhooks in `SOUS_FILES_WEBHOOKS`:

```toml
# secrets/webhooks.toml, which SOUS_FILES_WEBHOOKS_FILE names
[users]
url = "https://users.internal/webhooks/sous-files"
secrets = ["whsec_..."]

[posts]
url = "https://posts.internal/webhooks/sous-files"
secrets = ["whsec_..."]
```

Then name one of them in each API key. This is an example with a bucket for each service:

```toml
# secrets/api-keys.toml
[users]
secret_sha256 = "<64 hexadecimal digits>"
buckets = ["users"]
webhook = "users"

[posts]
secret_sha256 = "<64 hexadecimal digits>"
buckets = ["posts"]
webhook = "posts"
```

In a bucket that the services share, `key_prefixes` keeps their files apart:

```toml
# secrets/api-keys.toml
[users]
secret_sha256 = "<64 hexadecimal digits>"
buckets = ["media"]
key_prefixes = ["users/"]
webhook = "users"

[posts]
secret_sha256 = "<64 hexadecimal digits>"
buckets = ["media"]
key_prefixes = ["posts/"]
webhook = "posts"
```

The API key that created an upload decides where its events go, not the bucket or the key of the file. Several API keys can name the same webhook, and one without `webhook` uses the default webhook.

An endpoint that is slow or fails does not delay the events for other webhooks.

### Add the first named webhook

1. **Update all nodes** to a version that knows `SOUS_FILES_WEBHOOKS`. An older node sends every event to the default webhook, whichever API key it belongs to.
2. **Add `SOUS_FILES_WEBHOOKS` and the `webhook` of the API keys,** and restart every node.
3. **Let a new service create uploads** only when all nodes have restarted. When you move an existing service to a webhook of its own, keep its old endpoint until then, because nodes that have not restarted still send events there.

Before a rollback to a version that does not know `SOUS_FILES_WEBHOOKS`, remove every `webhook` from the API keys, because that version does not start with one. It needs the default webhook, and sends all events there.

### Change the configuration

A node looks up the webhook of the API key for every try. After a restart, a new URL, secret or `webhook` therefore also applies to events that wait, to their retries and to redeliveries. Tries that are under way finish with the old one.

What happens to the waiting events of an API key that you remove depends on `SOUS_FILES_WEBHOOKS`:

- **Without named webhooks,** they are sent to the default webhook, signed with its secrets.
- **With at least one,** sous-files cannot know which service they belong to. They wait, without using up tries, until the API key is back. This also applies to API keys that you removed before you added the first named webhook.

In both cases, a node warns about them when it starts.

So remove an API key only when its uploads have ended and none of their events is `pending`. To send events that wait, add the API key again under the same name. Its secret can be a new one.

**Keep the last table in `SOUS_FILES_WEBHOOKS` until no event of a removed API key is `pending`,** also when no API key names it any more. Without it, the default webhook gets the events of that service.

## Rotate the secret

1. Create a new secret in another file and put it first: `SOUS_FILES_WEBHOOK_SECRETS="whsec_new whsec_old"`. Restart every node. Each request now carries a signature for both.
2. Switch your receiver to the new secret.
3. Remove the old secret from `SOUS_FILES_WEBHOOK_SECRETS` and restart every node.

No event fails verification in between, so there is no need to stop anything.

For a webhook in `SOUS_FILES_WEBHOOKS`, do the same with its `secrets`, such as `secrets = ["whsec_new", "whsec_old"]`. The receivers of the other webhooks do not have to change anything.
