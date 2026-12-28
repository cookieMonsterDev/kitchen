# sous-files glossary

The domain language of this app. Use these words in code, docs, and reviews.

## Uploads

**Upload**:
One promise by a client to place one file at one key of a bucket. It is `pending` until it becomes `completed`, `rejected` or `expired`. An import creates one that is `completed` from the start.
_Avoid_: transfer, asset

**Cancelled upload**:
An upload that the user's backend deleted before it completed. It is `rejected` with the code `cancelled`.
_Avoid_: aborted upload (which is said of multipart uploads)

**Deleted upload**:
An upload that the user's backend deleted after it completed. It stays `completed`, and its record stays too, unless retention deletes it. The time of the request is in `deleted_at`, which cancelled and rejected uploads can also have.
_Avoid_: removed upload

**Failed upload**:
An upload that is `expired` or `rejected`, so it has no verified file. Only the setting for its retention has this name.
_Avoid_: the status `failed` (which jobs and events have)

**Retention**:
How long the records of ended events and uploads are kept. An event counts from its creation, and an upload from the last thing that happened to it. Without a setting, both stay forever.
_Avoid_: expiry (which an upload has), lifetime (which a URL has)

**Pruning**:
Deleting old records from the database, one round a day. It never deletes a file.
_Avoid_: deletion (which is of files), cleanup, garbage collection

**Used key**:
The bucket and key of a completed upload whose record was pruned. No other upload can have them.
_Avoid_: tombstone, reserved key

**Detached upload**:
An upload that pruning took away from its API key, because it has too many rows for one transaction. Requests for it answer `404`, and its rows go in several steps. Until then its jobs and events are still in the lists, but cannot be retried or redelivered.
_Avoid_: hidden upload, orphan

**Deletion**:
Removing the file of a completed upload and all its outputs from the bucket. It is repeated until nothing is left. Only completed uploads have one: deleting the file of a rejected or cancelled upload is part of its checks.
_Avoid_: cleanup, purge

**Import**:
Creating an upload for a file that is in the bucket already. The file is verified first, and an import that fails leaves neither an upload nor a change in the bucket.
_Avoid_: registration, adoption

**Waiting upload**:
An upload that is `pending`. Limits count these.
_Avoid_: open upload, active upload

**Multipart upload**:
An upload whose file the client sends in parts. The provider keeps them until sous-files joins them to the file or aborts the multipart upload, which deletes them. Azure cannot abort, and deletes them itself after a week.
_Avoid_: chunked upload, resumable upload

**Part**:
One piece of the file of a multipart upload, sent with its own presigned URL. All but the last have the same size.
_Avoid_: chunk, segment, block (except for Azure's own API)

**File**:
The bytes a client stored for an upload, or that were there before an import, together with what verification learned about them.
_Avoid_: object, blob (except for the provider's own API)

**Download URL**:
A presigned URL with which anyone can read one file until it expires: that of a completed upload, or one output of a completed job.
_Avoid_: link, signed URL, share

**Bucket**:
A storage container at a provider, known to clients only by its configured alias.
_Avoid_: container (except for Azure's own API), store

**API key**:
A credential of the user's backend. It limits which buckets and key prefixes its uploads may use, and decides which webhook gets their events.
_Avoid_: client, account, token

**Owner**:
The person or tenant in the user's own product on whose behalf an upload is requested. The uploads of one owner that wait for a file are limited.
_Avoid_: user, customer

**External ID**:
The ID of the caller's own record of the file. sous-files stores and returns it, and lists uploads by it.
_Avoid_: reference, foreign ID

**Idempotency key**:
A value chosen by the caller that identifies one request to create or import an upload, or to process one again. Repeating the request returns the same upload and starts nothing.
_Avoid_: request ID

**Signal**:
Any hint from outside that a file may have arrived: the completion call or a bucket event. It is never proof, and leads to a check. Scheduled checks need no signal.
_Avoid_: notification, callback

**Bucket event**:
A message in which a provider says that it stored files. Its sender is the provider itself or a service in between, such as Amazon SNS. It is a signal.
_Avoid_: event (which sous-files sends), bucket notification

**Event token**:
The secret that the sender of bucket events must know. Each bucket has its own.
_Avoid_: API key (which belongs to the user's backend)

**Check**:
One look at the bucket for the file of an upload, followed by verification when the file is there.
_Avoid_: poll, scan

**Verification**:
Comparing a stored file with what the upload promised: size, checksum and content type. An import has promised no size and no checksum.
_Avoid_: validation (used for requests and configuration)

**Grace period**:
The time after an upload's URL expires during which checks continue, for clients that started late.
_Avoid_: timeout

**File version**:
The provider's identity of the exact bytes that were verified. Processing reads only this version.
_Avoid_: revision

## Processing

**Recipe**:
A named list of jobs to run on a completed upload. The content type or the request chooses it when the upload is created; the name `none` means no processing. A later request can run another one, or the same again.
_Avoid_: pipeline, preset, profile

**Job**:
One entry of a recipe applied to one upload, such as its thumbnails or a conversion. It is `pending` until it becomes `completed` or `failed`.
_Avoid_: task, step

**Run**:
One pass of a recipe over the file of an upload. A later run replaces the jobs that have the same names, with their outputs.
_Avoid_: reprocessing, version (which a file has)

**Stale output**:
A file that an earlier run stored and the later one did not replace. It stays in the bucket until the upload is deleted, but no job names it.
_Avoid_: orphan

**Class**:
The jobs that share one limit for running ffmpeg: those that make images or only examine a file, or those that make video or audio.
_Avoid_: queue, type

**Attempt**:
One try at running a job, counted before the work starts. It is given back when the bucket or the node could not do its part.
_Avoid_: run (which is of a whole recipe), execution

**Probe**:
A job that makes no outputs, and only finds out the media of a file and whether other jobs could use it.
_Avoid_: inspection, check (which looks for the file of an upload)

**Output**:
A file a job stores in the bucket.
_Avoid_: result, derivative, artifact

**Product**:
A file ffmpeg made on the temporary disk. It becomes an output when it is stored.
_Avoid_: output (which is in the bucket)

**Stage**:
A group of products of one job that can be stored in any order. The next stage follows when all of them are stored, so that a playlist never comes before the files it names.
_Avoid_: batch, phase

**Poster**:
An image of one frame of a video.
_Avoid_: preview, still

**Fit**:
What a thumbnail shows of the picture: all of it (`contain`), or a square from its center (`cover`).
_Avoid_: crop mode, scaling

**Quality**:
How closely a JPEG, WebP or AVIF image resembles its original, from 1 to 100. The same number looks about the same in each format.
_Avoid_: compression level

**Resolution**:
The number of pixels on the shorter side of a video, as in 720p. The size of a thumbnail is that of its longer side.
_Avoid_: quality (which belongs to images), rendition

**Track**:
The picture or the sound in a file, which can have several of each.
_Avoid_: stream (which an `hls` job makes)

**Stream**:
A video in the form of playlists and segments, which a player loads while it plays.
_Avoid_: track (which is the picture or the sound in a file)

**Variant**:
A stream in one resolution, with a playlist of its own.
_Avoid_: rendition, quality level

**Playlist**:
The text file that names the segments of a variant. The master playlist, which a player reads first, names the playlists of all variants.
_Avoid_: manifest

**Segment**:
A few seconds of a variant in a file of their own.
_Avoid_: chunk, part (which belongs to multipart uploads)

**Media**:
What a job learned about a file: its dimensions, duration and codecs.
_Avoid_: metadata (which the caller sends)

## Webhooks

**Webhook**:
An endpoint of the user that gets events, with the secrets that sign them. The default webhook gets those of every API key that names no other one.
_Avoid_: destination, subscription, target

**Event**:
A recorded fact about an upload or job that the user's API is told about.
_Avoid_: message, notification

**Delivery**:
Sending one event to the webhook of its API key, repeated until the endpoint accepts it or the retries end.
_Avoid_: dispatch, push

**Try**:
One request to the webhook for a delivery, or one check or deletion since the last one that did not fail. Counting tries spaces out the next ones.
_Avoid_: attempt (used for jobs)

**Redelivery**:
A new series of delivery tries for an event, started by the user.
_Avoid_: replay

## Lists

**Page**:
The part of a list of uploads, jobs or events that one request returns, the newest first.
_Avoid_: batch, chunk

**Cursor**:
The text that names where the next page of a list starts. Only sous-files knows what it means.
_Avoid_: offset, page number, token

## Nodes

**Node**:
One running sous-files process. Nodes share the work through their database: a file on one machine, or PostgreSQL.
_Avoid_: instance, server

**Worker**:
The part of a node that takes one kind of work: the checks of a bucket, its deletions, its jobs of one class, the deliveries to a webhook, or pruning.
_Avoid_: consumer, loop

**Queue**:
The work for one kind of worker that is due, but that no node has taken yet.
_Avoid_: backlog

**Outage**:
A time in which a node cannot take work, because its database fails. All its workers share one, and it ends only when none of them has failed for a while.
_Avoid_: downtime, incident

**Role**:
What a node does: answer the API, with checks, deletions, deliveries and pruning, run jobs, or both.
_Avoid_: mode

**Lease**:
A node's time-limited, renewable right to work on one check, job, deletion or delivery, or on a round of pruning. When it ends, another node may take the work.
_Avoid_: lock, claim
