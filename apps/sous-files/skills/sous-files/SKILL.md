---
name: sous-files
description: >
  Use when an app sends files to a bucket through sous-files, a self-hosted server that issues
  presigned URLs, verifies uploaded files, processes them with ffmpeg and reports through
  webhooks: requesting uploads, handling its webhooks, writing recipes for thumbnails, conversion,
  HLS or file dimensions, letting users download files, hosting it, or choosing between the task
  skills listed in this file. Read first, before any other sous-files skill.
metadata:
  purpose: >-
    Entry point for sous-files. States the rules every task shares (who talks to whom, what is
    final, what may arrive twice, which values are secret) and routes to the uploads, recipes and
    hosting skills.
  type: core
  library: 'sous-files'
  library_version: '1.0.0'
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/start/introduction.md'
  - 'cookieMonsterDev/kitchen:apps/sous-files/GLOSSARY.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/reference/api.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/webhooks.md'
---

# sous-files

sous-files is one HTTP server with a SQLite file, or PostgreSQL for several machines. It replaces the cloud functions that apps use
to confirm bucket uploads:

1. Your backend stores its own record of the file, then asks sous-files for an upload.
2. The browser or app sends the file directly to the bucket with the presigned URL.
3. sous-files finds the file, verifies size, content type and checksum, and runs the jobs of a
   recipe, if there is one.
4. It tells your backend about each step with signed webhooks.

It has no client library: every call is plain HTTP with JSON.

## Task skills

| Need to…                                                                  | Read                 |
| ------------------------------------------------------------------------- | -------------------- |
| Request an upload, send the file, receive and verify webhooks             | `sous-files-uploads` |
| Let a user download or open a file or an output                           | `sous-files-uploads` |
| Import files that were in the bucket before sous-files                    | `sous-files-uploads` |
| Find uploads, failed jobs or failed events, and repeat them               | `sous-files-uploads` |
| Make thumbnails, convert images, video or audio, stream video with HLS    | `sous-files-recipes` |
| Find out the dimensions, duration and codecs of files                     | `sous-files-recipes` |
| Run a new or changed recipe on files that were processed before           | `sous-files-recipes` |
| Run the Docker image, set up buckets, events, CORS, several nodes         | `sous-files-hosting` |

## Rules for every task

- **Only the backend talks to sous-files.** An API key never goes into a browser or an app. Those
  get only the presigned request of one upload, or a download URL of one file.
- **A presigned URL is a secret until it expires.** Whoever has it can store the file, or read
  it with a download URL. Keep it out of logs, analytics and error reports.
- **Create your own record first** and send its ID as `external_id`. Every answer and webhook
  returns it.
- **Every request to create, import or process needs an `Idempotency-Key`.** Repeat a
  request that timed out with the same key and the same body, and you get the same upload.
- **Decide by `status` and `code`.** The texts in `message` are for people and may change. Ignore
  fields and event types you do not know.
- **`upload.completed` is final until you delete the upload, `upload.expired` is not.** An expired
  upload can still complete when its file is found later. At some providers, the client can still
  [replace a completed file](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#without-create-only-uploads) until its URL
  expires.
- **Delete files through sous-files**, with `DELETE /v1/uploads/{id}`. It also deletes the outputs and
  stops running jobs.
- **Webhooks arrive at least once and in any order.** Handle each `webhook-id` once.
- **Aliases and names are part of stored data.** Do not rename a bucket alias, an API key or a
  recipe while uploads use it.
- A checksum is base64, not hexadecimal. Times are RFC 3339 in UTC, sizes are bytes.

## Common Mistakes

- **CRITICAL — Calling the API from the browser.** That publishes the API key, with which anybody
  can create uploads. Add an endpoint to your backend that checks the user and passes on only
  `request` (or `multipart`) and the upload ID.
- **HIGH — Marking the file as usable when the `PUT` succeeds.** The client only claims it. Wait
  for `upload.completed`, or for `file.ready` when a recipe runs.
- **HIGH — Building the URL of the file from the user's file name.** Choose a new, unpredictable
  `key` for each upload, such as `users/<id>/<random>.png`. Two uploads cannot share a key.
- **MEDIUM — Polling `GET /v1/uploads/{id}` instead of receiving webhooks.** Use it to debug and
  to repair missed events.

## References

- [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/): how to try it locally.
- [Glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/GLOSSARY.md): what upload, check, signal, recipe, job and output mean.
- [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/api/) and [webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/webhooks/): every field, status and code.
