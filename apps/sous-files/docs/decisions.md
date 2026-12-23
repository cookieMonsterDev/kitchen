# Design decisions

Choices that are not obvious from the code, with the reason for each.

## Database

**SQLite is the only database.** The service then runs without a database server. The price is that all nodes must be on one machine. PostgreSQL would lift that limit, but every query, test and failure would exist twice.

**Times are Unix milliseconds, flags are 0 or 1, and structured values are JSON.** SQLite has no types of its own for them.

**Work queues are time columns.** Uploads (for checks), jobs and events (for deliveries) each have `due_at`. A row may be taken once that time has passed. Taking a row sets a lease token and moves the time to the end of the lease; renewing moves it again. When a node crashes, the row becomes due by itself.

**A node writes through one connection.** SQLite allows one writer at a time. Queueing in the process is fair and cheap, while competing connections would wait and fail with `SQLITE_BUSY`.

**A node pauses for a millisecond between transactions.** Nodes that share the file cannot queue: SQLite makes them poll for the lock. Next to a busy node without this pause, another one waited up to 10 seconds for its turn; with it, less than one.

**Older versions accept newer migrations.** During a rolling update an old node may restart after a new one has migrated. Startup therefore ignores migrations it does not know, and each migration must keep the previous version working.

## Docker image

**ffmpeg is compiled from source.** That pins the exact version by checksum, leaves out networking, and enables only the formats sous-files supports, so an untrusted file reaches little parser code. The codec libraries come from the pinned Debian release and receive its security updates when the image is rebuilt.

**AVIF uses libaom.** SVT-AV1 failed on images of 65 pixels and smaller, could not write alpha, and was slower on a 12-megapixel still.

## Uploads

**The bucket is the only proof.** The completion call, bucket events and the schedule all lead to the same check, so a false signal does no harm, and a lost one costs only time while the upload is waiting. Only a clear "not there" from the bucket expires an upload. An error of the bucket postpones the check, however long it lasts. Only an upload that has already expired is given up after a day of errors, until the next signal.

**A failed check is repeated soon, a check without a file ever later.** After an error of the bucket the next check follows after a second, then after two, up to 15 minutes. While the file is just not there, the wait grows with the age of the upload. A check that crashes its node is repeated when its lease ends, without a limit: it reads only the first bytes of a file and its checksum, and decodes nothing.

**Each bucket has its own places for checks.** A bucket that hangs would otherwise fill the places of all others.

**A new upload asks the bucket about its key first.** Not every provider refuses to replace a file, and a client should learn about a taken key before it sends gigabytes. The price is one request to the bucket for each new upload.

**A rejected file is deleted twice.** Its presigned URL still works until it expires, so a client could store the file again. The second deletion runs a minute after that. A new upload can take the key in between, which cancels the second deletion.

**A URL can outlive its upload.** After a rejection, a new upload can take the key while the old URL still works, and the file sent to that URL is then verified as the new one. Waiting for the URL to expire would block a retry for an hour. Both clients were allowed to write this key, and a promised checksum rules it out.

**A completed upload keeps its key for good**, even after your app deletes the file. One key then never stands for two files, so a late check of one upload cannot delete the file of another. Use a new key for each upload.

**One bucket has one alias.** Taken keys are recorded by alias. With two aliases for a bucket, a rejected upload could delete the verified file of another.

**An unknown type is not compared.** `application/octet-stream` means "unknown", and SeaweedFS replaces it with a type guessed from the key. Comparing the two would delete good files.

**Clocks must be synchronized.** URLs, leases and schedules are times. The machine needs NTP, because the provider checks the times too; a few seconds of difference do no harm.

**Records are kept forever.** Idempotency keys and events stay valid without a time limit. Deleting old rows is not implemented.

## Limits

**`429` for one API key, `503` for the node.** When an API key exceeds its own request rate, open requests or waiting uploads, the answer is `429`. When the node or something it needs is at capacity, it is `503`. Load balancers and monitoring treat `503` as a sick node, which one busy API key must not cause. Both carry `Retry-After`.

**Rates are counted per node, waiting uploads in the database.** A shared counter for each request would cost more than the request. The waiting limits are exact across nodes.

## Load

**Writes are committed in groups.** A disk confirms a limited number of commits per second. Each node collects the writes that arrive while the previous commit runs, up to 256, and commits them together. If the database refuses one, the group is repeated without it, so a bad write fails alone. The queue is bounded; when it is full, the answer is `503`.

**Nodes ask for due work every 500 ms.** Work that a node creates itself wakes it at once. The interval matters only for work from other nodes and from the schedule.

## Storage

**sous-files signs requests itself.** Google's create-only header needs Google's variant of Signature V4, which the AWS SDK does not have. The two differ only in names, so one small signer covers every provider. The published examples of both are part of the tests.

**The server uses presigned URLs too.** Its own requests then share the one code path that clients depend on.

## Webhooks

**The body is stored, not built when sending.** It is written in the transaction that changes the upload, so an event exists exactly when the change does, and every try sends the same bytes.

**Deliveries have no order.** Keeping the order would let one failing event block all later ones.

## Telemetry

**Spans use the OpenTelemetry API directly.** Spans of the `tracing` library would also appear in the JSON logs. Only log messages of sous-files itself are exported, because those of libraries may contain anything.

**TLS uses aws-lc-rs.** rustls has deprecated its other provider, `ring`.
