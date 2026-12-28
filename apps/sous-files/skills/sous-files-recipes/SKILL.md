---
name: sous-files-recipes
description: >
  Use when sous-files should process uploaded files: writing recipes in TOML for thumbnails and
  video posters, converting images (JPEG, PNG, WebP, AVIF), video (MP4, WebM) or audio (MP3, AAC,
  Opus, FLAC, WAV), making HLS streams, finding out the dimensions, duration and codecs of files
  without making others (probe), running a changed recipe on old files, choosing sizes, formats
  and limits, using the outputs in an app, or fixing failed jobs such as invalid_file,
  limit_exceeded, missing_track or conversion_failed.
metadata:
  purpose: >-
    Writes recipes that start, match the intended uploads and make files the app can use, and
    explains where the outputs are and what to do when a job fails.
  type: sub-skill
  library: 'sous-files'
  library_version: '1.0.0'
requires:
  - sous-files
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/processing.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/reference/configuration.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/guides/webhooks.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-files/reference/api.md'
---

# sous-files recipes

This skill builds on `sous-files`. Read it first for the rules every task shares.

## Setup

Write the recipes into a file, name it in `SOUS_FILES_RECIPES_FILE`, and restart every node:

```toml
[[recipe]]
name = "photo"
match = ["image/*"]

[[recipe.job]]
name = "thumbnail"
kind = "thumbnail"
format = "webp"
sizes = [320, 1280]

[[recipe]]
name = "video"
match = ["video/*"]

[[recipe.job]]
name = "poster"
kind = "thumbnail"
format = "jpeg"
sizes = [640]

[[recipe.job]]
name = "stream"
kind = "hls"
resolutions = [720, 1080, 360]

# Has no match, so it runs only when a request names it.
[[recipe]]
name = "avatar"

[[recipe.job]]
name = "square"
kind = "thumbnail"
format = "jpeg"
sizes = [128]
fit = "cover"
```

A node with an invalid recipe does not start, and says which job is wrong.

## Core Patterns

### Choose the job

| Kind        | Fields                 | Makes                                                                     |
| ----------- | ---------------------- | ------------------------------------------------------------------------- |
| `thumbnail` | `format`, `sizes`      | One image for each size. The size limits the longer side                  |
| `convert`   | `format`               | One file in the resolution of the original                                |
| `hls`       | `resolutions`          | A stream in several resolutions. A resolution limits the shorter side     |
| `probe`     | none                   | No file. Only fills `file.media`, and refuses damaged or too large files  |

| Input              | `thumbnail` | `convert` to                        | `hls` |
| ------------------ | ----------- | ----------------------------------- | ----- |
| Still image        | yes         | `jpeg`, `png`, `webp`, `avif`       | no    |
| GIF                | yes         | images, `mp4`, `webm`               | no    |
| Video              | yes         | images, `mp4`, `webm`, all audio    | yes   |
| Audio              | no          | `mp3`, `aac`, `opus`, `flac`, `wav` | no    |

A `probe` reads all of these types. Use it when the app needs only dimensions, duration or codecs, for
example to reserve space for originals. Every other job fills `file.media` too, so do not add a probe
to them:

```toml
[[recipe]]
name = "inspect"
match = ["image/*", "video/*", "audio/*"]

[[recipe.job]]
name = "media"
kind = "probe"
```

Two fields are optional:

- `fit = "cover"` makes the images of a `thumbnail` square, from the center of the picture. Use it for
  avatars and grids. The default, `contain`, shows the whole picture.
- `quality`, from 1 to 100, is for `thumbnail` and `convert` to `jpeg`, `webp` or `avif`. The default is
  80, and the same number looks about the same in each format. A node with a `quality` for `png`, video
  or audio does not start.

Nothing is ever enlarged: a square is smaller than its size when the picture is. Metadata such as GPS
positions is removed from outputs. The original keeps it, so do not show that to other users.

### Choose the recipe of an upload

- Without `recipe` in the request, the first recipe whose `match` fits the `content_type` runs.
- `"recipe": "avatar"` names one. `"recipe": "none"` skips processing.
- The answer to the create shows the recipe that will run, or `null`.

### Use the outputs

Outputs go to the same bucket, under names you can compute:

| Job         | Key, for `ann/dog.mov`                                               |
| ----------- | -------------------------------------------------------------------- |
| `thumbnail` | `ann/dog.mov.outputs/poster/640.jpg`                                 |
| `convert`   | `ann/dog.mov.outputs/<job>/file.mp4`                                 |
| `hls`       | `ann/dog.mov.outputs/stream/master.m3u8`, with its files next to it  |

`jobs[].outputs` in `job.completed` and `file.ready` has the keys with size, dimensions and
duration. `file.media` has those of the original. A completed `probe` has `"outputs": []`. Use an
output only after its job has `"status": "completed"`.

For a stream, give the player the URL of `master.m3u8`. Safari plays it directly; elsewhere use
[hls.js](https://github.com/video-dev/hls.js). The player must be able to read the whole folder, so
a presigned URL for the playlist alone is not enough. Open only the folder of the outputs to it,
through your backend or a CDN with signed cookies, and keep the bucket private. Many players start
with the first resolution of the recipe, so begin with the one that most viewers can load at once.

Every other output can have a presigned download URL: send its key as `output_key` to
`POST /v1/uploads/{id}/download` (see `sous-files-uploads`). To delete the original with all its
outputs, delete the upload with `DELETE /v1/uploads/{id}`.

### Run a recipe on old files

A changed recipe applies to new uploads only. Restart every node with it, then ask for each old file.
`GET /v1/uploads?status=completed` lists their IDs (see `sous-files-uploads`). Skip those with a
`deleted_at` or with a `content_type` that the recipe does not support:

```sh
curl -X POST "$SOUS_FILES_URL/v1/uploads/$UPLOAD_ID/process" \
  -H "Authorization: Bearer $SOUS_FILES_API_KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: photo-v2-$UPLOAD_ID" \
  -d '{ "recipe": "photo" }'
```

- Each job replaces the one with the same name and its outputs, under the same keys. A CDN or browser
  can show the old files until its cache is cleared. For a new URL, give the job another name.
- Files that the job no longer makes stay in the bucket until the upload is deleted, but are not in
  `outputs` any more.
- `409 job_pending`: a job with one of these names has not ended. Wait for `file.ready`.
- `file.ready` arrives again, with all jobs of the upload. Its job IDs are those in the answer.
- Send a few at a time: the jobs share the queue with those of new uploads.
- A file that sous-files does not know must be imported first (see `sous-files-uploads`), which runs a
  recipe too.

### Set the limits

| Need                                   | Variable                                                          |
| -------------------------------------- | ----------------------------------------------------------------- |
| Larger photos than 50 megapixels       | `SOUS_FILES_MAX_IMAGE_PIXELS` and `SOUS_FILES_IMAGE_MEMORY_BYTES`  |
| Longer video than one hour             | `SOUS_FILES_MAX_VIDEO_SECONDS` and `SOUS_FILES_VIDEO_TIMEOUT_SECONDS` |
| More conversions at the same time      | `SOUS_FILES_IMAGE_JOBS`, `SOUS_FILES_VIDEO_JOBS`                  |

The machine needs memory for `IMAGE_JOBS × IMAGE_MEMORY_BYTES + VIDEO_JOBS × VIDEO_MEMORY_BYTES`,
12 GiB with the defaults.
[Processing](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/processing/#what-a-video-needs) has measured times: an hour of 4K at 60
frames per second takes 1.5 hours and more on 6 fast cores.

### Fix a failed job

`error.code` says what happened:

| Code                | What to do                                                                      |
| ------------------- | ------------------------------------------------------------------------------- |
| `invalid_file`      | The file is damaged or has an unsupported codec. Ask the user for another one    |
| `limit_exceeded`    | Raise the limit that `message` names, then retry. Or accept the refusal          |
| `missing_track`     | The job needs sound or a picture that the file does not have                     |
| `file_changed`      | Replaced or deleted: upload it under a new key. Archived: restore it, then retry |
| `conversion_failed` | Too slow, out of memory, or ffmpeg gave up, three times. Look at the limits       |
| `interrupted`       | The node died during the last attempt. Look at its memory                        |
| `unavailable`       | The bucket, disk or ffmpeg failed for 24 hours. Fix it, then retry               |
| `upload_deleted`    | The upload was deleted before the job ended. It cannot be retried                |

`GET /v1/jobs?status=failed` lists the failed jobs (see `sous-files-uploads`). Retry with
`POST /v1/jobs/{id}/retry`. The upload stays `completed` when a job fails.

## Common Mistakes

- **CRITICAL — A job that the matched files cannot give, such as `hls` or `mp4` with
  `match = ["image/*"]`.** The node refuses to start, and with it the whole API. Test new recipes
  before a deployment: start the image with them and wait for `/health/ready`.
- **HIGH — Showing outputs before `file.ready` or `job.completed`.** Attempts can leave some files
  behind before the job has succeeded.
- **HIGH — Renaming or removing a recipe or a job while uploads wait.** Uploads that need the
  recipe do not complete until it is back. Job names are part of the output keys.
- **HIGH — Adding the first `probe`, `fit` or `quality` while some nodes still run an older version.**
  Those do not start with it. Upgrade all nodes first, then change the recipes.
- **MEDIUM — Taking a completed `probe` for proof that a whole recording is intact.** It decodes only
  its first readable picture or sound.
- **MEDIUM — Expecting old files to follow a changed recipe.** A job keeps the settings from the
  moment it was created, and a retry uses them again. Ask to process the file again instead.
- **MEDIUM — `convert` to `mp4` for playback on slow connections.** That is one large file in full
  resolution. Use `hls`.
- **MEDIUM — AVIF or HLS on a tiny server without measuring.** They need the most processor time.

## Completion

- The node starts with the recipes, and `/health/ready` answers `200`.
- An upload of each type you support shows the expected `recipe` in its answer.
- `file.ready` arrives with every job `completed`, and the output keys exist in the bucket. After a
  `probe`, `file.media` is filled.
- The app copes with a job that failed: it shows a placeholder.

## References

- [Processing](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/processing/): every field, codec, format, limit and error code.
- [Configuration](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/configuration/): the variables with their defaults.
