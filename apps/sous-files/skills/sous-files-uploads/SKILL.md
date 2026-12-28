---
name: sous-files-uploads
description: >
  Use when an app's backend requests uploads from sous-files or receives its webhooks: POST
  /v1/uploads, Idempotency-Key, external_id, presigned PUT from a browser or app, large files in
  parts, importing files that are in the bucket already, asking for a check, presigned download
  URLs with a file name for files and outputs, cancelling an upload or deleting its files,
  verifying Standard Webhooks signatures, handling upload.completed, upload.rejected,
  upload.expired, upload.deleted, job.completed, job.failed and file.ready, listing uploads, failed
  jobs or failed events, or debugging an upload that stays pending or was rejected.
metadata:
  purpose: >-
    Writes the backend endpoint that creates uploads, the client code that sends the file, the
    webhook handler that updates the app's own record exactly once, and the endpoint that lets a
    user download the file.
  type: sub-skill
  library: 'sous-files'
  library_version: '1.0.0'
requires:
  - sous-files
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/reference/api.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/webhooks.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/storage.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/providers/azure-blob-storage.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/bucket-events.md'
---

# sous-files uploads

This skill builds on `sous-files`. Read it first for the rules every task shares.

## Setup

The backend needs the address of sous-files, the secret of an API key and the secret of the webhook
that gets the events of this API key:

```sh
SOUS_FILES_URL=https://files.example.com
SOUS_FILES_API_KEY=...
SOUS_FILES_WEBHOOK_SECRET=whsec_...
```

```ts
// On your backend, after you checked that this user may upload this file.
export async function createUpload(record: FileRecord) {
  const response = await fetch(`${process.env.SOUS_FILES_URL}/v1/uploads`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${process.env.SOUS_FILES_API_KEY}`,
      'content-type': 'application/json',
      'idempotency-key': record.id,
    },
    body: JSON.stringify({
      bucket: 'photos', // the alias, not the name of the bucket
      key: `users/${record.userId}/${record.id}.png`,
      content_type: record.contentType,
      size: record.size, // exact, in bytes
      owner: record.userId,
      external_id: record.id,
    }),
  });
  if (!response.ok) throw new Error(`sous-files: ${response.status} ${await response.text()}`);
  const upload = await response.json();
  await database.setUploadId(record.id, upload.id);
  return { id: upload.id, request: upload.request }; // all that the client needs
}
```

## Core Patterns

### Send the file from the client

```ts
const { method, url, headers } = request;
const stored = await fetch(url, { method, headers, body: file });
if (stored.ok) await fetch(`/api/files/${fileId}/uploaded`, { method: 'POST' }); // your backend
```

- Send exactly the returned headers and exactly `size` bytes.
- `403` usually means that the URL has expired. `409` or `412` means that the key has a file, which
  can be the client's own after a repeated `PUT`. Azure answers `403` for that too, and B2, Spaces,
  Wasabi and Garage replace the file instead.
- A browser needs a CORS rule on the bucket. `sous-files-hosting` has it.

### Report that the file was sent

`POST /v1/uploads/{id}/check` from the backend, with the ID from your record, starts the
verification at once. Without it the file is found anyway, by a
[bucket event](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/bucket-events/) or a scheduled check, only later. The answer is `202`;
the result comes as a webhook.

### Send a large file in parts

Add `"multipart": true` from about 100 MB, and always above 5 GiB (4000 MiB at Azure). The answer
has `multipart.part_size` and `multipart.parts` instead of `request`. Part `i` is the bytes from
`i * part_size`. Send the parts in any order, a few at a time, repeat those that fail, then report
the file. sous-files joins them: do not collect ETags or complete the upload at the provider. The
[API docs](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/api/#send-a-large-file-in-parts) have the code.

### Receive webhooks

Verify the raw body before parsing it. Libraries for
[Standard Webhooks](https://github.com/standard-webhooks/standard-webhooks) exist for most
languages:

```ts
import { Webhook } from 'standardwebhooks';

const webhook = new Webhook(process.env.SOUS_FILES_WEBHOOK_SECRET!);

export async function POST(request: Request): Promise<Response> {
  const body = await request.text();
  let event: any;
  try {
    event = webhook.verify(body, Object.fromEntries(request.headers));
  } catch {
    return new Response('invalid signature', { status: 400 });
  }
  const eventId = request.headers.get('webhook-id')!;
  await database.transaction(async (tx) => {
    if (!(await tx.insertHandledEvent(eventId))) return; // a repeated delivery
    const { upload, file, rejection, jobs } = event.data;
    // An earlier try, or another API key, can have the same external ID.
    const record = await tx.findRecord({ id: upload.external_id, uploadId: upload.id });
    if (!record) return;
    // Events arrive in any order, so none may move a record back to an earlier step.
    switch (event.type) {
      case 'upload.completed':
        return tx.markStoredUnlessReady(record, file);
      case 'upload.rejected':
        return tx.markRejected(record, rejection.code);
      case 'upload.expired':
        return tx.markMissingUnlessStored(record);
      case 'upload.deleted':
        return tx.markDeleted(record); // no other event may undo this
      case 'file.ready':
        return tx.markReady(record, file.media, jobs, event.timestamp);
    }
  });
  return new Response(null, { status: 204 });
}
```

| Event                         | What to do                                                               |
| ----------------------------- | ------------------------------------------------------------------------ |
| `upload.completed`            | The file is stored and verified. Final until `upload.deleted`            |
| `upload.rejected`             | By its `code`: `cancelled` is your own request, else let the user retry  |
| `upload.expired`              | No file so far. Must not undo `upload.completed`                         |
| `upload.deleted`              | Its file and outputs are gone. Final, though its `status` is `completed` |
| `job.completed`, `job.failed` | One job ended. Can be ignored when you wait for `file.ready`             |
| `file.ready`                  | All jobs ended. Look at the `status` of each. A retry or run repeats it  |

`file.media` is `null` unless a job has examined the file. If the app needs only dimensions or duration,
add a `probe` job (see `sous-files-recipes`).

Answer `2xx` within 15 seconds, also to types you do not know, and do slow work afterwards. Of two
`file.ready` events for one upload, the later `timestamp` counts. Compare it as a time, not as text.

### Try again after a rejection or expiry

Create a new upload with a new `Idempotency-Key`, such as `<record id>-2`. A key of the bucket is
free again when its upload has expired, or was rejected and its file is deleted.

### Let a user download a file

Ask for a presigned URL each time a user wants the file, after you checked that they may see it:

```ts
export async function downloadUrl(record: FileRecord, outputKey?: string): Promise<string> {
  const path = `/v1/uploads/${record.uploadId}/download`;
  const response = await fetch(process.env.SOUS_FILES_URL + path, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${process.env.SOUS_FILES_API_KEY}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({
      output_key: outputKey, // from jobs[].outputs; without it, the file of the upload
      filename: record.name, // the browser saves the file under this name
    }),
  });
  if (!response.ok) throw new Error(`sous-files: ${response.status}`);
  return (await response.json()).url; // redirect to it, or use it in an <img>
}
```

- The URL works for 5 minutes. `lifetime_seconds` changes that, up to the maximum of the node. Do
  not store or log it: ask again.
- `filename` may have 1 to 255 bytes, and no `/`, `\` or control characters. Clean a name that a
  user chose, or the answer is `422`.
- With a `filename`, the browser saves the file. With `"disposition": "inline"`, or with neither
  `disposition` nor `filename`, it may show it instead. Use that only for types you know, never for
  HTML or SVG of users: their scripts would run on the domain of the bucket.
- Not every provider documents that a URL can replace these headers. See
  [Storage](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#download-urls).
- A URL works for one file, so not for an HLS stream. See `sous-files-recipes`.

### Import a file that is in the bucket already

For files from before sous-files. The key, the `Idempotency-Key` and your own record work as for a
new upload, but there is no `size` and no presigned URL:

```ts
await fetch(`${process.env.SOUS_FILES_URL}/v1/uploads/import`, {
  method: 'POST',
  headers: {
    authorization: `Bearer ${process.env.SOUS_FILES_API_KEY}`,
    'content-type': 'application/json',
    'idempotency-key': `import-${record.id}`,
  },
  body: JSON.stringify({
    bucket: 'photos',
    key: record.key, // as it is in the bucket
    content_type: record.contentType, // optional if the file is stored with the right type
    owner: record.userId,
    external_id: record.id,
  }),
});
```

- The answer is `201` with a `completed` upload and its `jobs`. The webhooks are the usual ones.
- An error stores nothing and never changes the file. `422` names what is wrong with it:
  `file_not_found`, `content_type_mismatch`, `content_mismatch`, `unreadable` or a limit.
- `DELETE /v1/uploads/{id}` deletes the file. Do not import files that must outlive their record.
- `409 outputs_exist` means that files are under `<key>.outputs/`, where jobs would replace them.
- For many files, send a few requests at a time: each one waits for the bucket.

### Cancel an upload or delete its files

`DELETE /v1/uploads/{id}` from the backend, for example when a user removes a picture or closes an
account. Do not delete the files in the bucket yourself.

- A waiting or expired upload is cancelled: it becomes `rejected` with the code `cancelled`,
  and `upload.rejected` arrives. For an expired one, no file is deleted.
- A completed upload loses its file and everything under `<key>.outputs/`. It stays `completed` and
  gets a `deleted_at`. `upload.deleted` arrives when all of it is gone.
- The answer is `202` while files are being deleted, and `200` once they are gone. Repeating the
  call is safe.
- For a rejected upload whose file was kept (`keep_rejected`), this deletes the file that is at the
  key now, also one that your backend stored there itself.
- The bucket key of a completed upload is never free again. Use a new `key` for a new file.

### Find out why an upload is stuck

`GET /v1/uploads/{id}` lists the status, the jobs with their errors, and every event with its tries
and last error. A failed job can run again with `POST /v1/jobs/{id}/retry`, an event can be sent
again with `POST /v1/events/{id}/redeliver`.

Without the ID of the upload, find it in a list:

- `GET /v1/uploads?external_id=<record id>`, or `?status=pending&owner=<user id>` after a
  `429 too_many_waiting_uploads`.
- `GET /v1/jobs?status=failed` and `GET /v1/events?status=failed`, to repair many at once after a
  wrong limit or when your endpoint was down for days.

```ts
async function callSousFiles(method: string, path: string) {
  const headers = { authorization: `Bearer ${process.env.SOUS_FILES_API_KEY}` };
  while (true) {
    const response = await fetch(process.env.SOUS_FILES_URL + path, { method, headers });
    if (response.ok) return response.json();
    if (response.status === 404) return null; // retention deleted it after it was listed
    if (response.status !== 429) throw new Error(`sous-files: ${response.status}`);
    // Thousands of events reach the limit. A proxy may answer without the header.
    const seconds = Number(response.headers.get('retry-after')) || 1;
    await new Promise((resolve) => setTimeout(resolve, seconds * 1000));
  }
}

export async function redeliverFailedEvents() {
  let cursor: string | null = null;
  do {
    const query = new URLSearchParams({ status: 'failed', limit: '100', ...(cursor && { cursor }) });
    const page = await callSousFiles('GET', `/v1/events?${query}`);
    for (const { id } of page.events) await callSousFiles('POST', `/v1/events/${id}/redeliver`);
    cursor = page.next_cursor; // a page can be empty and still have a next one
  } while (cursor);
}
```

| Answer                         | Meaning                                                | Send again?                   |
| ------------------------------ | ------------------------------------------------------ | ----------------------------- |
| `409 idempotency_conflict`     | The key belongs to a request with another body         | With a new `Idempotency-Key`  |
| `409 key_taken`                | The bucket key has a file, or an upload has or had it  | With another `key`            |
| `409 outputs_exist`            | Files are where the outputs of an import would go      | After you moved them          |
| `409 upload_not_completed`     | Only completed uploads can be downloaded or processed  | After `upload.completed`      |
| `409 upload_deleted`           | The upload, or that of the job to retry, was deleted   | No                            |
| `422 unknown_output`           | No completed job of the upload has this `output_key`   | No                            |
| `422 multipart_required`       | The file is too large for a single `PUT`               | With `"multipart": true`      |
| Another `422`                  | A field is wrong or over a limit; `message` names it   | No                            |
| `429`                          | A limit of this API key or owner                       | After `Retry-After`           |
| `503`                          | The node or the bucket cannot take it now              | After `Retry-After`, same key |

## Common Mistakes

- **CRITICAL — Parsing the body before verifying it.** `JSON.stringify(await request.json())` is
  not the signed text. Verify the raw body, and refuse the request when it fails.
- **CRITICAL — Trusting the client's `size`, `content_type` or `key`.** Your backend decides them.
  Serve files that users sent from another domain than your app, and do not accept `image/svg+xml`
  or `text/html` unless you need them.
- **HIGH — Handling an event twice.** Store the `webhook-id` in the transaction that applies the
  event.
- **HIGH — Letting `upload.expired` or a late `upload.completed` overwrite a newer state.** Events
  arrive in any order, and `file.ready` often comes before `upload.completed`. Never move a record
  back to an earlier step, and let nothing undo `upload.deleted`.
- **HIGH — A new `Idempotency-Key` for each retry of a create.** After a timeout that creates a
  second upload, which gets `409 key_taken`. Derive the key from your record.
- **MEDIUM — Sending the checksum in hexadecimal.** `checksum_sha256` is base64 of the 32 bytes.
- **MEDIUM — Streaming the `PUT` with chunked encoding.** Set `Content-Length` to `size`.

## Completion

- A file sent with the returned request leads to `upload.completed`, and your record is updated
  once, also when you redeliver the event.
- An HTML page of the promised size, sent as `image/png`, leads to `upload.rejected`, and the user
  can try again. Most providers refuse a file of another size themselves, so that leads to no event
  before `upload.expired`.
- A request with a wrong signature gets `400` and changes nothing.
- A download saves the file under the name you asked for, and a deleted upload gives no URL.
- No API key and no presigned URL appears in the client bundle or in logs.

## References

- [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/api/): every field, answer and error code.
- [Webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/webhooks/): bodies, retries, verifying without a library, rotating the
  secret.
- [Storage](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/): what each provider enforces.
