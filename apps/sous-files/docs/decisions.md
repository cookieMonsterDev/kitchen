# Design decisions

Choices that are not obvious from the code, with the reason for each.

## Database

**One set of SQL for both databases.** Queries go through sqlx's `Any` driver and use only what SQLite and PostgreSQL share. The schema has just `TEXT` and `BIGINT` columns: times are Unix milliseconds and structured values are JSON. This gives up native JSON and timestamp types, and avoids a second implementation that could behave differently.

**Work queues are time columns.** Uploads (for checks), jobs and events (for deliveries) each have `due_at`. A row may be taken once that time has passed. Taking a row sets a lease token and moves the time to the end of the lease; renewing moves it again. When a node crashes, the row becomes due by itself.

**SQLite writes share one connection.** SQLite allows one writer at a time. Queueing in the process is fair and cheap, while competing connections would wait and fail with `SQLITE_BUSY`.

**Older versions accept newer migrations.** During a rolling update an old node may restart after a new one has migrated. Startup therefore ignores migrations it does not know, and each migration must keep the previous version working.

## Docker image

**ffmpeg is compiled from source.** That pins the exact version by checksum, leaves out networking, and enables only the formats sous-files supports, so an untrusted file reaches little parser code. The codec libraries come from the pinned Debian release and receive its security updates when the image is rebuilt.

**AVIF uses libaom.** SVT-AV1 failed on images of 65 pixels and smaller, could not write alpha, and was slower on a 12-megapixel still.
