# sous-files glossary

The domain language of this app. Use these words in code, docs, and reviews.

## Uploads

**Upload**:
One promise by a client to place one file at one key of a bucket. It is `pending` until it becomes `completed`, `rejected` or `expired`.
_Avoid_: transfer, asset

**File**:
The bytes a client stored for an upload, together with what verification learned about them.
_Avoid_: object (except for the provider's own API), blob

**Bucket**:
A storage container at a provider, known to clients only by its configured alias.
_Avoid_: container, store

**API key**:
A credential of the user's backend. It limits which buckets and key prefixes its uploads may use.
_Avoid_: client, account, token

**Owner**:
The person or tenant in the user's own product on whose behalf an upload is requested. Limits apply per owner.
_Avoid_: user, customer

**Idempotency key**:
A value chosen by the caller that identifies one request to create an upload, so repeating the request returns the same upload.
_Avoid_: request ID

**Signal**:
Any hint that a file may have arrived: the completion call, a bucket event, or the check schedule. A signal is never proof.
_Avoid_: notification, callback

**Check**:
One look at the bucket for the file of an upload, followed by verification when the file is there.
_Avoid_: poll, scan

**Verification**:
Comparing a stored file with what the upload promised: size, checksum and content type.
_Avoid_: validation (used for requests and configuration)

**Grace period**:
The time after an upload's URL expires during which checks continue, for clients that started late.
_Avoid_: timeout

**File version**:
The provider's identity of the exact bytes that were verified. Processing reads only this version.
_Avoid_: revision

## Processing

**Recipe**:
A named list of jobs to run on a completed upload, chosen by content type or by the request. The name `none` means no processing.
_Avoid_: pipeline, preset, profile

**Job**:
One entry of a recipe applied to one upload: a thumbnail, a conversion or an HLS package.
_Avoid_: task, step

**Attempt**:
One try at running a job, counted before the work starts.
_Avoid_: run, execution

**Output**:
A file a job stores in the bucket.
_Avoid_: result, derivative, artifact

## Webhooks

**Event**:
A recorded fact about an upload or job that the user's API is told about.
_Avoid_: message, notification

**Delivery**:
Sending one event to the webhook endpoint, repeated until the endpoint accepts it or the retries end.
_Avoid_: dispatch, push

**Redelivery**:
A new series of delivery tries for an event, started by the user.
_Avoid_: replay

## Cluster

**Node**:
One running sous-files process.
_Avoid_: instance, worker, server

**Role**:
What a node does: answer the API, process jobs, or both.
_Avoid_: mode

**Lease**:
A node's time-limited, renewable right to work on one check, job or delivery. When it ends, another node may take the work.
_Avoid_: lock, claim
