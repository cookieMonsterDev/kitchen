---
title: API
description: Every endpoint of the HTTP API, with its fields, answers, error codes and limits.
order: 1
---

Requests and answers are JSON. Times are RFC 3339 in UTC, sizes are bytes and checksums are base64. The [glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/GLOSSARY.md) defines the terms, and [Configuration](../configuration/) covers API keys, buckets and limits.

| Endpoint | Purpose |
| --- | --- |
| [`POST /v1/uploads`](#create-an-upload) | Create an upload and get its presigned URLs |
| [`POST /v1/uploads/import`](#import-a-file) | Create an upload for a file that is in the bucket already |
| [`GET /v1/uploads/{id}`](#read-an-upload) | Read an upload, its jobs and its events |
| [`GET /v1/uploads`](#list-uploads-jobs-and-events) | List uploads, for example those of an owner |
| [`POST /v1/uploads/{id}/check`](#ask-for-a-check) | Report that the file was sent |
| [`POST /v1/uploads/{id}/download`](#download-a-file) | Get a presigned URL to download the file or an output |
| [`POST /v1/uploads/{id}/process`](#process-a-file-again) | Run a recipe on the file of a completed upload |
| [`DELETE /v1/uploads/{id}`](#delete-an-upload) | Cancel an upload, or delete its file and outputs |
| [`GET /v1/jobs`](#list-uploads-jobs-and-events) | List jobs, for example those that failed |
| [`POST /v1/jobs/{id}/retry`](#retry-a-job) | Run a failed job again |
| [`GET /v1/events`](#list-uploads-jobs-and-events) | List webhook events, for example those that failed |
| [`POST /v1/events/{id}/redeliver`](#redeliver-an-event) | Send a webhook event again |
| [`POST /v1/bucket-events/{alias}`](#receive-a-bucket-event) | Receive a report of the bucket that it stored files |
| `GET /health/live` | `200` while the process runs |
| `GET /health/ready` | `200` while the node can read its database, otherwise `503` |

## Authentication

Every endpoint needs an API key, except the health endpoints and the one for [bucket events](#receive-a-bucket-event):

```
Authorization: Bearer <key>
```

An API key belongs on your backend, never in a browser or an app. It sees only the uploads it created; those of other keys answer `404`.

## Create an upload

```sh
curl -X POST https://files.example.com/v1/uploads \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: avatar-7f3a" \
  -d '{
    "bucket": "photos",
    "key": "ann/cat.png",
    "content_type": "image/png",
    "size": 48213,
    "owner": "ann",
    "external_id": "7f3a",
    "metadata": { "album": "pets" }
  }'
```

| Field | Rule |
| --- | --- |
| `bucket` | Alias of a configured bucket |
| `key` | 1 to 900 bytes, no control characters and no `\`. No segment between `/` may be empty, `.` or `..`, or end in `.outputs` |
| `content_type` | The type the file is stored with, such as `image/png`. Parameters are allowed, commas are not |
| `size` | Exact size of the file. More than 5 GiB, or 4000 MiB at Azure, needs `multipart` |
| `checksum_sha256` | Optional. SHA-256 of the file, in base64 rather than hexadecimal |
| `owner` | 1 to 255 bytes, no control characters |
| `external_id` | Optional. [The ID of your own record](#link-it-to-your-own-record), with 1 to 255 bytes and no control characters |
| `metadata` | Optional. Any JSON object of at most 8 KiB, returned in answers and webhooks |
| `recipe` | Optional. Name of the [recipe](../../guides/processing/#recipes) to run on the file, or `none`. Without it, the `content_type` decides |
| `multipart` | Optional. `true` to [send the file in parts](#send-a-large-file-in-parts), which needs a `size` of at least 1 |

Unknown fields are refused. The answer is `201`:

```json
{
  "id": "upl_01a2a3e8f640704cb667567975fb636f",
  "status": "pending",
  "bucket": "photos",
  "key": "ann/cat.png",
  "content_type": "image/png",
  "size": 48213,
  "checksum_sha256": null,
  "owner": "ann",
  "external_id": "7f3a",
  "recipe": "photo",
  "metadata": { "album": "pets" },
  "created_at": "2026-01-15T10:00:00Z",
  "expires_at": "2026-01-15T11:00:00Z",
  "finished_at": null,
  "deleted_at": null,
  "file": null,
  "rejection": null,
  "request": {
    "method": "PUT",
    "url": "https://…",
    "headers": { "content-type": "image/png" }
  }
}
```

`recipe` is the one that will run, or `null` for none. `request` appears only in this answer. With `multipart`, the answer has [`multipart`](#send-a-large-file-in-parts) instead. Anyone who has a presigned URL can use it until `expires_at`, so keep it out of logs.

### Link it to your own record

Most APIs keep a record of each file in their own database. Create that record first and send its ID as `external_id`. Every answer and every [webhook](../../guides/webhooks/#body) returns it, so your webhook handler knows which record to update.

The same ID also makes a good `Idempotency-Key`: if your API stops before it has stored the answer, it can repeat the request and gets the same upload. A second upload for the same record, for example after the first one expired, needs another key, such as `7f3a-2`. sous-files does not require `external_id` to be unique, so store the `id` of the upload in your record too, and ignore events about another one.

### Repeat a request safely

`Idempotency-Key` is required: 1 to 255 visible ASCII characters, unique for each upload of an API key. After a timeout or a `5xx`, send the same request with the same key:

- The same body returns the same upload with `200`. `request` or `multipart` has the same URLs, and is missing once the upload is no longer `pending` or the URLs have expired.
- A different body returns `409 idempotency_conflict`. The order and spacing of the JSON do not matter.
- This holds without a time limit, unless [retention](../configuration/#retention) is configured. Once the record of the upload is deleted, the same request counts as a new one: it creates another upload, or answers `409 key_taken` if the old one was `completed` or a later upload has the key.

### Send the file

Send `request` from your backend, or pass it to the browser or app that has the file:

```js
await fetch(request.url, {
  method: request.method,
  headers: request.headers,
  body: file,
});
```

- Set exactly the returned headers.
- The body must be exactly `size` bytes. `Content-Length` is signed too: browsers set it themselves, while a backend that streams must set it instead of using chunked encoding. Azure does not enforce the size; the check rejects a file of another size.
- A browser also needs a CORS rule on the bucket that allows `PUT` and the returned headers from your origin.

Any `2xx` answer of the provider means that the file is stored. Then [ask for a check](#ask-for-a-check). `403` usually means that the URL has expired or the request differs from what was signed. `412`, or `409` at some providers, means that the key already has a file. Azure answers `403` for that too. After a repeated `PUT` that can be your own, so ask for a check as well.

An upload keeps its key until it is `expired`, or `rejected` and its file is deleted. A `completed` one keeps it for good, also after you [delete its files](#delete-an-upload) and after its record is [deleted](../configuration/#retention). To try again, create a new upload with a new `Idempotency-Key`.

### Send a large file in parts

A single `PUT` can store at most 5 GiB (4000 MiB at Azure), and starts again from zero when the connection breaks. With `"multipart": true` the client sends the file in parts and repeats only those that fail. This is worthwhile from about 100 MB, and required above 5 GiB (4000 MiB). The largest file has 1000 parts of that size, if the [bucket](../configuration/#buckets) allows it.

The answer then has `multipart` instead of `request`:

```json
{
  "multipart": {
    "part_size": 16777216,
    "parts": [
      { "method": "PUT", "url": "https://…", "headers": {} },
      { "method": "PUT", "url": "https://…", "headers": {} }
    ]
  }
}
```

Cut the file into pieces of `part_size` bytes. The first piece belongs to the first entry of `parts`, and the last piece is the rest. There are at most 1000 parts of at least 16 MiB. This sends four at a time:

```js
async function sendParts(file, { part_size, parts }) {
  const waiting = [...parts.entries()];

  async function sendNext() {
    while (waiting.length > 0) {
      const [index, part] = waiting.shift();
      const start = index * part_size;
      await sendPart(part, file.slice(start, start + part_size));
    }
  }

  await Promise.all([sendNext(), sendNext(), sendNext(), sendNext()]);
}

async function sendPart({ method, url, headers }, body) {
  for (const seconds of [0, 1, 2, 4, 8, 16]) {
    await new Promise((resolve) => setTimeout(resolve, seconds * 1000));
    const response = await fetch(url, { method, headers, body }).catch(() => null);
    if (response?.ok) return;
    if ([403, 404].includes(response?.status)) break;
  }
  throw new Error("cannot send a part of the file");
}
```

- Send the parts in any order. A part that is sent again replaces the earlier one.
- The rules for the headers and `Content-Length` are those of a single `PUT`.
- To continue after the page was closed, [repeat the request](#repeat-a-request-safely) to get the same URLs, and send the parts that are missing. Your app has to remember which ones were stored.
- All parts must be sent before `expires_at`. For large files, [raise the lifetime of the URLs](../configuration/).
- `403` has the same meaning as for a single `PUT`. `404` means that the upload has ended and its URLs no longer work. At Azure they work until they expire, but the parts are no longer used.

When every part is stored, [ask for a check](#ask-for-a-check). sous-files then joins the parts to the file and verifies it. You do not collect the `ETag` headers or complete the upload at the provider yourself. While a part is missing, the upload stays `pending`.

## Import a file

```sh
curl -X POST https://files.example.com/v1/uploads/import \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: import-7f3a" \
  -d '{
    "bucket": "photos",
    "key": "2019/cat.png",
    "owner": "ann",
    "external_id": "7f3a"
  }'
```

Creates an upload for a file that is in the bucket already, for example one from before you used sous-files. It can then be processed, downloaded and deleted like any other.

| Field | Rule |
| --- | --- |
| `bucket`, `key`, `owner`, `external_id`, `metadata` | As when you [create an upload](#create-an-upload) |
| `content_type` | Optional. Without it, the type that the file is stored with counts |
| `recipe` | Optional. Name of the [recipe](../../guides/processing/#recipes) to run on the file, or `none`. Without it, the content type decides |

The file is verified while you wait: its size and content type must fit the [bucket](../configuration/#buckets), and its first bytes the content type. If you send a `content_type`, the file must be stored with the same one. A file that is stored without a type, with one that has no `/`, such as `png`, or as `application/octet-stream` or `binary/octet-stream` gets the one that you send, which changes nothing in the bucket. The bucket still serves such a file with the type it is stored with, and a browser may then guess that it is a web page and run its scripts, so also send the `content_type` when you ask for its [download URL](#download-a-file).

The answer is `201` with the upload in the form of [`GET`](#read-an-upload). It is `completed` at once, with its `file` and its `jobs`, and [`upload.completed`](../../guides/webhooks/#events) follows. `size` is that of the file, and `expires_at` is the same as `created_at`, because there is no URL. `Idempotency-Key` is required and works [as for a new upload](#repeat-a-request-safely). It must also differ from those of your new uploads.

**An import never changes or deletes a file that is in the bucket.** If it fails, the answer is an error and nothing is stored, so you can try again with the same `Idempotency-Key`. There are two things to know before you import a file:

- [`DELETE`](#delete-an-upload) deletes the file, as for every upload.
- Files under `<key>.outputs/` would be replaced by those of jobs, and deleted with the upload. If there are any, the answer is `409 outputs_exist`. Move them away first. This also happens when the outputs are those of a sous-files whose database you lost.

An import takes a few requests to the bucket and counts against the [request rate](#limits) of the API key. To import many files, send a few requests at a time.

## Read an upload

```sh
curl https://files.example.com/v1/uploads/upl_01a2a3e8f640704cb667567975fb636f \
  -H "Authorization: Bearer $API_KEY"
```

The answer is `200` with the upload as above, without `request` or `multipart`, with its `jobs` in the order of the recipe and its `events`, oldest first. Jobs of a [later recipe](#process-a-file-again) come after the others. For a completed upload these fields are filled in:

```json
{
  "status": "completed",
  "finished_at": "2026-01-15T10:00:09Z",
  "file": {
    "size": 48213,
    "content_type": "image/png",
    "checksum_sha256": null,
    "version": { "etag": "\"9b2cf535f27731c974343645a3985328\"", "version_id": null },
    "media": { "width": 1600, "height": 1200, "duration_seconds": null, "video_codec": null, "audio_codec": null }
  },
  "jobs": [
    {
      "id": "job_01a2a3e91b0c7a30b5d1c2f4e6a71234",
      "name": "web",
      "kind": "convert",
      "status": "completed",
      "attempts": 1,
      "outputs": [
        {
          "key": "ann/cat.png.outputs/web/file.avif",
          "content_type": "image/avif",
          "size": 20817,
          "width": 1600,
          "height": 1200,
          "duration_seconds": null
        }
      ],
      "error": null,
      "finished_at": "2026-01-15T10:00:11Z"
    }
  ],
  "events": [
    {
      "id": "evt_01a2a3e91b0c7a30b5d1c2f4e6a78901",
      "type": "upload.completed",
      "status": "delivered",
      "tries": 1,
      "last_error": null,
      "created_at": "2026-01-15T10:00:09Z"
    }
  ]
}
```

| `status` | Meaning |
| --- | --- |
| `pending` | Waiting for the file, or verifying it |
| `completed` | The file is stored and verified. `file.version` identifies the verified bytes. With a `deleted_at`, the file is [deleted](#delete-an-upload) |
| `rejected` | The file did not match the upload, or the upload was [cancelled](#delete-an-upload). `rejection` has a `code` and a `message` |
| `expired` | No file arrived in time, or not all of its parts. It is only checked again when you ask for it or a [bucket event](../../guides/bucket-events/) names its key, and can then still become `completed`. Except at Azure, the parts of a multipart upload are deleted, so create a new upload instead |

A rejection has one of these codes:

| `rejection.code` | Meaning |
| --- | --- |
| `size_mismatch` | The file has another size |
| `content_type_mismatch` | The file is stored with another content type. For `application/octet-stream` only Azure is checked: elsewhere the URL enforces the type, and SeaweedFS reports a guess instead |
| `content_mismatch` | The first bytes clearly belong to another type, such as HTML sent as `image/png` |
| `checksum_mismatch` | The file has another SHA-256 checksum |
| `unreadable` | The client archived the file, encrypted it with a key of its own, let the provider copy it from another place and the copy was not finished, or gave it a time at which it disappears. An upload is rejected for this only at [Azure](../../providers/azure-blob-storage/#what-differs-from-s3). An [import](#import-a-file) of an archived file is refused at every provider |
| `cancelled` | You [deleted the upload](#delete-an-upload) before it completed |

`file.media` is `null` until a job has examined the file, so it stays `null` without a recipe. A [`probe`](../../guides/processing/#only-examine-files) is a job that does only that. `width` and `height` are those of the image as it is displayed. The other fields are `null` for a still image. An animated GIF has a duration and the video codec `gif`.

| `status` of a job | Meaning |
| --- | --- |
| `pending` | Waiting, running, or waiting for its next attempt |
| `completed` | Its `outputs` are in the bucket. A `probe` has none, so the list is empty |
| `failed` | It is not tried again by itself. `error` has a [`code`](../../guides/processing/#failures) and a `message` |

An event is `pending` until your endpoint accepts it (`delivered`) or the retries end (`failed`).

## List uploads, jobs and events

```sh
curl "https://files.example.com/v1/jobs?status=failed&limit=1" \
  -H "Authorization: Bearer $API_KEY"
```

`GET /v1/uploads`, `GET /v1/jobs` and `GET /v1/events` list what belongs to your API key, the newest first. The answer is `200` with one page:

```json
{
  "jobs": [
    {
      "id": "job_01a2a3e91b0c7a30b5d1c2f4e6a71234",
      "name": "web",
      "kind": "convert",
      "status": "failed",
      "attempts": 3,
      "outputs": [],
      "error": { "code": "conversion_failed", "message": "…" },
      "finished_at": "2026-01-15T10:01:24Z",
      "upload_id": "upl_01a2a3e8f640704cb667567975fb636f"
    }
  ],
  "next_cursor": "am9iXzAxYTJhM2U5MWIwYzdhMzBiNWQxYzJmNGU2YTcxMjM0"
}
```

The items are in `uploads`, `jobs` or `events`, with the fields that they have when you [read an upload](#read-an-upload). An upload comes without its `jobs` and `events`, and each job and event also has the `upload_id`.

All parameters are optional. An item must match every filter:

| Parameter | Lists | Rule |
| --- | --- | --- |
| `status` | All | One of the statuses under [Read an upload](#read-an-upload), such as `failed` |
| `bucket` | Uploads, jobs | Alias of the bucket |
| `owner` | Uploads | The `owner` of the upload |
| `external_id` | Uploads | The [ID of your own record](#link-it-to-your-own-record). Several uploads can have the same |
| `upload_id` | Jobs, events | The `id` of the upload |
| `type` | Events | The [type of the event](../../guides/webhooks/#events), such as `job.failed` |
| `limit` | All | Most items on a page: 1 to 100, by default 50 |
| `cursor` | All | The `next_cursor` of the page before |

Unknown and repeated parameters are refused.

To get the next page, repeat the request with the same filters and with `next_cursor` as `cursor`. **Go on until `next_cursor` is `null`**, also after a page with few items or none: a request looks at no more than the newest 2,000 items that are left. The filters `bucket`, `owner` and `type` can make a page short for this reason, and so can `status` together with `external_id` or `upload_id`. To find few items among very many, add a `status`, an `external_id` or an `upload_id`, which are looked up directly.

- What is created while you go through the pages does not move them. It is on the first page of the next request without a `cursor`.
- An item counts with the status it has when its page is read. You can therefore retry the jobs or redeliver the events of a page before you ask for the next one.
- Records that [retention](../configuration/#retention) deleted are missing. A `cursor` still works when the item that it stands for is gone.
- Do not build a `cursor` yourself. Its content can change.

## Ask for a check

```sh
curl -X POST https://files.example.com/v1/uploads/upl_01a2a3e8f640704cb667567975fb636f/check \
  -H "Authorization: Bearer $API_KEY"
```

Call this once, when the client reports that it has sent the file. The answer is `202` with the upload as it is now; the result follows as a webhook. Without this call the file of a `pending` upload is still found, only later. An `expired` upload is checked only after this call or a [bucket event](../../guides/bucket-events/), as long as no newer upload has its key. For a completed or rejected upload the call changes nothing.

## Download a file

```sh
curl -X POST https://files.example.com/v1/uploads/upl_01a2a3e8f640704cb667567975fb636f/download \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "output_key": "ann/cat.png.outputs/web/file.avif",
    "filename": "My cat.avif"
  }'
```

The answer is `200` with a presigned URL. A `GET` downloads the file directly from the bucket, without an API key:

```json
{ "url": "https://…", "expires_at": "2026-01-15T10:05:00Z" }
```

Every field is optional. A request without a body gets a URL for the file of the upload, with the headers it is stored with.

| Field | Rule |
| --- | --- |
| `output_key` | The `key` of one of the `outputs` in the [`jobs`](#read-an-upload) of the upload. Without it, the URL is for the file of the upload |
| `lifetime_seconds` | How long the URL works: 1 up to [`SOUS_FILES_MAX_DOWNLOAD_URL_LIFETIME_SECONDS`](../configuration/). The default is `300`, or the maximum if that is shorter |
| `filename` | The name under which a browser saves the file: 1 to 255 bytes, no control characters, no `/` and no `\`. Other characters than ASCII are allowed |
| `disposition` | `attachment` to save the file, or `inline` to show it in the browser. The default is `attachment` if there is a `filename` |
| `content_type` | The `Content-Type` of the download, such as `text/plain; charset=utf-8`. The rules are those of an upload |
| `cache_control` | The `Cache-Control` of the download, such as `private, max-age=60`: 1 to 255 visible ASCII characters and spaces between them |

- Only a `completed` upload that you have not [deleted](#delete-an-upload) has download URLs, and of its outputs only those of `completed` jobs.
- The API key must still be allowed to use the bucket and the key of the upload. Otherwise the answer is `403`.
- Whoever has the URL can use it until `expires_at`. It cannot be taken back, so keep it short-lived and out of logs, and ask for it only when a user who may see the file wants it.
- The URL is signed with all of these fields. If somebody changes one, the bucket answers `403`. After `expires_at` most providers answer `403` too, and some, such as Garage, `400`.
- The [provider](../../guides/storage/#download-urls) must support `filename`, `disposition`, `content_type` and `cache_control`. Not every one documents that.
- With `inline`, or with neither `disposition` nor `filename`, an [HTML or SVG file](../../guides/storage/#html-and-svg) of a user can run scripts on the domain of the bucket.
- A URL works for one file. For a [stream](../../guides/processing/#streaming), which has many, use a CDN or a proxy.

## Process a file again

```sh
curl -X POST https://files.example.com/v1/uploads/upl_01a2a3e8f640704cb667567975fb636f/process \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: photo-v2-7f3a" \
  -d '{ "recipe": "photo" }'
```

Runs a recipe on the file of a `completed` upload, for example after you have changed the recipe, or one that did not exist when the file was sent. `recipe` is required. It must support the `content_type` of the upload, but its `match` does not matter.

The answer is `202` with the upload in the form of [`GET`](#read-an-upload). Its `recipe` is now this one, and its `jobs` include the new ones, as the recipe is configured now.

- **A new job replaces the one with the same name,** together with its `outputs` and its ID. Until it has completed, the old outputs have no [download URLs](#download-a-file). Jobs with other names stay as they are.
- **The new outputs have the same keys as before,** so they replace the old files. [Processing](../../guides/processing/#process-files-again) says what that means for a CDN, and for files that the recipe no longer makes.
- **A job that has not ended cannot be replaced.** If the upload has one with a name of this recipe, the answer is `409 job_pending`. Wait for `file.ready` and send the request again.
- The jobs read exactly the file that was verified. If it is gone or was replaced, they fail with `file_changed`.
- When all jobs of the upload have ended, [`file.ready`](../../guides/webhooks/#events) is sent again.
- The API key must still be allowed to use the bucket and the key of the upload. Otherwise the answer is `403`.

`Idempotency-Key` is required, with the [same rules](#repeat-a-request-safely) as for a new upload: the same upload and recipe answer `200` with the upload as it is now and start nothing, others answer `409 idempotency_conflict`. To run the same recipe once more, use a new key. A request that was refused does not use up its key. Once [retention](../configuration/#retention) has deleted the upload, the answer is `404`, also for a repeated request. These keys are separate from those of uploads and imports.

## Delete an upload

```sh
curl -X DELETE https://files.example.com/v1/uploads/upl_01a2a3e8f640704cb667567975fb636f \
  -H "Authorization: Bearer $API_KEY"
```

What this does depends on the `status` of the upload:

- **`pending`:** the upload is cancelled. It becomes `rejected` with the code `cancelled`, and [`upload.rejected`](../../guides/webhooks/#events) is sent. Its parts are deleted, and so is a file that was already stored.
- **`expired`:** the upload is cancelled too, so it can no longer complete. No file is deleted, because the last check found none: one that is at the key now can be somebody else's.
- **`completed`:** the file and everything under `<key>.outputs/` are deleted, also when you [imported](#import-a-file) the file. The upload stays `completed`, and `upload.deleted` is sent when all of it is gone. Jobs that have not ended fail with the code `upload_deleted`, and no failed job can be [retried](#retry-a-job).
- **`rejected`:** the file is deleted if the bucket kept it because of [`keep_rejected`](../configuration/#buckets), whatever that setting is now. Otherwise it is gone already, and the upload only gets its `deleted_at`. No event is sent.

The answer has the upload as it is now, with the time of the request in `deleted_at`. It is `202` while files are being deleted and `200` once they are gone, so you can repeat the call to follow the deletion, or after a timeout. When the bucket fails, sous-files tries again until it succeeds, at least every 15 minutes.

- The upload, its `file`, `jobs` and `events` can still be read, until [retention](../configuration/#retention) deletes them if it is configured. The `outputs` of its jobs are those that were deleted.
- Every upload keeps its `Idempotency-Key` as long as its record, also a cancelled one. A completed upload keeps its bucket key too, while that of a cancelled one is free when its file is deleted.
- [Download URLs](#download-a-file) stop working when the files are deleted, except in some [versioned buckets](../../guides/storage/#versioned-buckets).
- If something else has replaced a rejected file that the bucket kept, the file that is at the key now is deleted. A file that was kept by a version of sous-files without this endpoint is not known, so delete it yourself.
- Whoever has the presigned URL can store a file at the key again until the URL expires, and a slow request ends even later. sous-files therefore deletes the file once more, a minute after the [grace period](../configuration/) that follows `expires_at`. An import has no such URL, so its file is deleted once, unless the key belonged to an earlier upload whose URL may still work. After the cancellation of a multipart upload this can take until 11 minutes after your request.
- If a job was running, it may store outputs until it notices the deletion. The files then stay up to one [lease](../configuration/) longer, and `upload.deleted` comes after that. This is so for every kind of job, also for a `probe`.

## Retry a job

```sh
curl -X POST https://files.example.com/v1/jobs/job_01a2a3e91b0c7a30b5d1c2f4e6a71234/retry \
  -H "Authorization: Bearer $API_KEY"
```

Starts a `failed` job again with new attempts. The answer is `202` with the job, in the form shown under `jobs`. When it ends, its event and `file.ready` are sent, as [after the first run](../../guides/webhooks/#job-events). The job does what the recipe said when the job was created, even if the recipe has changed since. To use the recipe as it is now, [process the file again](#process-a-file-again). For a job that has not failed the answer is `409 job_not_failed`, and for one of a [deleted upload](#delete-an-upload) `409 upload_deleted`.

## Redeliver an event

```sh
curl -X POST https://files.example.com/v1/events/evt_01a2a3e91b0c7a30b5d1c2f4e6a78901/redeliver \
  -H "Authorization: Bearer $API_KEY"
```

Starts a new series of tries, also for an event that was already delivered. While a try is running, the new series starts only if that try fails. The answer is `202` with the event, in the form shown under `events`. It is `404` when [retention](../configuration/#retention) has deleted the event.

## Receive a bucket event

Your provider calls `POST /v1/bucket-events/{alias}` when it has stored a file, so that the check starts even if no client asks for it. [Bucket events](../../guides/bucket-events/) describes the setup of each provider.

- `{alias}` is that of the bucket. It must have an `event_token_sha256`.
- The event token is accepted as `Authorization: Bearer <token>`, as the password of basic authentication, or as `?token=<token>`. The one in the query counts if there are several.
- The body is the event as the provider sends it, of at most 256 KiB and 1000 files. The `Content-Type` does not matter.

The answer is `200` with `{}` as soon as the checks are requested, also when no upload waits for the file. Events that report something else, such as a deleted file, are ignored. The handshakes of Amazon SNS and Azure Event Grid are answered too.

## Errors

```json
{ "error": { "code": "key_taken", "message": "another file or upload has this key" } }
```

Decide by `code`; the text of `message` may change.

| Status | `code` | Meaning | Send again? |
| --- | --- | --- | --- |
| `400` | `malformed_json` | The body is not JSON | No |
| `400` | `invalid_cursor` | The `cursor` is not the `next_cursor` of this [list](#list-uploads-jobs-and-events) | Without `cursor` |
| `400` | `unknown_event` | The body is not a [bucket event](#receive-a-bucket-event) of a supported sender | No |
| `401` | `unauthorized` | The API key is missing or unknown, or a bucket event has no token | No |
| `403` | `forbidden` | The API key may not use this bucket and key, or no longer, or the bucket is not configured | No |
| `404` | `not_found` | No such path, upload, job or event for this API key, or its record was [deleted](../configuration/#retention), or no bucket with this alias accepts this event token | No |
| `405` | `method_not_allowed` | The path does not support the method | No |
| `409` | `idempotency_conflict` | The `Idempotency-Key` belongs to a different request | With a new `Idempotency-Key` |
| `409` | `key_taken` | Another file or upload has the key, or a completed upload had it | With another `key` |
| `409` | `outputs_exist` | The bucket has files under `<key>.outputs/` of the file to [import](#import-a-file) | After you moved them |
| `409` | `job_not_failed` | Only a failed job can be retried | No |
| `409` | `job_pending` | A job that the request to [process](#process-a-file-again) would replace has not ended | After `file.ready` |
| `409` | `upload_not_completed` | Only the files of a `completed` upload can be [downloaded](#download-a-file) or [processed](#process-a-file-again) | After `upload.completed` |
| `409` | `upload_deleted` | The upload, or that of this job, was [deleted](#delete-an-upload) | No |
| `413` | `body_too_large` | The request body exceeds 64 KiB, or a bucket event exceeds 256 KiB or 1000 files | No |
| `415` | `unsupported_media_type` | `Content-Type` is not `application/json` | No |
| `422` | `invalid_request` | A field, a parameter or the `Idempotency-Key` is invalid; `message` names it | No |
| `422` | `file_not_found` | The bucket has no file at the `key` to [import](#import-a-file) | When the file is there |
| `422` | `content_type_mismatch`, `content_mismatch`, `unreadable` | The file to import failed its verification, for the reason that a [rejection](#read-an-upload) with this code has | No |
| `422` | `file_too_large` | `size`, or that of the file to import, exceeds the limit of the bucket | No |
| `422` | `multipart_required` | `size` exceeds 5 GiB, or 4000 MiB at Azure, the limit of a single `PUT` | With `"multipart": true` |
| `422` | `content_type_not_allowed` | The bucket does not accept the `content_type` | No |
| `422` | `unknown_recipe` | No recipe has the name in `recipe` | No |
| `422` | `recipe_not_applicable` | The `recipe` has a job that does not support the `content_type` | No |
| `422` | `unknown_output` | No `completed` job of the upload has an output with this `output_key` | No |
| `429` | `rate_limited` | The API key sends too many requests, has too many open at once, or reads more than 4 [lists](#list-uploads-jobs-and-events) at once. For [bucket events](../../guides/bucket-events/): all senders together have too many open | After `Retry-After` |
| `429` | `too_many_waiting_uploads` | The API key or the owner has too many `pending` uploads | After `Retry-After` |
| `503` | `unavailable` | The node is at capacity, a request took over 30 seconds, or the database or bucket is unavailable | After `Retry-After` |

`Retry-After` is in seconds. Add a random delay when many clients wait at the same time.

## Limits

Each API key has [limits](../configuration/#api-keys) for its request rate and its waiting uploads. It can also have at most half of `SOUS_FILES_MAX_CONCURRENT_REQUESTS` open at a node, and read at most 4 [lists](#list-uploads-jobs-and-events) at the same time there, so that it cannot block the others.
