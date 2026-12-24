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

## Sandbox

**ffmpeg runs in a sandbox that sous-files sets up itself.** A new sous-files process limits itself and then becomes ffmpeg. This needs no extra rights, so it works in a default Docker container, and it costs less than a millisecond. Landlock decides about files. A filter of system calls (seccomp) decides about everything else: ffmpeg has no network and cannot reach other processes or start new ones, so killing it leaves nothing behind.

**The filter lists what is allowed.** A list of what is forbidden is never complete. With one, a hijacked ffmpeg could still slow down the server, open the database to other users and leave shared memory behind. The price is that a new version of ffmpeg, a codec or the C library can need a call that is not on the list. It then gets the answer of a kernel that does not know the call. Most programs can handle that, and otherwise the conversion fails, so run the end-to-end tests after such an update.

**The memory limit counts reserved memory.** Linux can also limit only the memory that a program uses. But that limit forgets memory that is made read-only, so a hijacked ffmpeg could take all of the machine. The price is that ffmpeg needs a higher limit than the memory it uses, and that its threads share one heap, which makes images of very many tiles slower.

**Landlock is optional, seccomp is not.** Not every kernel has Landlock. Without it, a hijacked ffmpeg could copy the database and mounted secrets into its output, or destroy them, so a node logs a warning when it starts. Without seccomp a node refuses to process files. This happens when Docker on an ARM Mac emulates the `amd64` image.

**The server hides its environment.** It can hold secrets, and ffmpeg runs as the same user. An init process in front of the server, as from `docker run --init`, has a readable copy, which only Landlock protects.

## Uploads

**The bucket is the only proof.** The completion call, bucket events and the schedule all lead to the same check, so a false signal proves nothing, and a lost one costs only time while the upload is waiting. Many signals for large files can delay the large files of others, so an app asks once for each upload. Only a clear "not there" from the bucket expires an upload. An error of the bucket postpones the check, however long it lasts. Only an upload that has already expired is given up after a day of errors, until the next signal.

**A failed check is repeated soon, a check without a file ever later.** After an error of the bucket the next check follows after a second, then after two, up to 15 minutes. While the file is just not there, the wait grows with the age of the upload. A check that crashes its node is repeated when its lease ends, without a limit: it reads only the first bytes of a file and its checksum, and decodes nothing.

**Each bucket has its own places for checks.** A bucket that hangs would otherwise fill the places of all others. Half of the places may read files of more than 16 MiB to the end for a checksum. Further checks of such files are repeated after 5 seconds, so that large files do not stop the rest.

**A new upload asks the bucket about its key first.** Not every provider refuses to replace a file, and a client should learn about a taken key before it sends gigabytes. The price is one request to the bucket for each new upload.

**A rejected file is deleted twice.** Its presigned URL still works until it expires, so a client could store the file again. The second deletion runs a minute after that. A new upload can take the key in between, which cancels the second deletion.

**A URL can outlive its upload.** After a rejection, a new upload can take the key while the old URL still works, and the file sent to that URL is then verified as the new one. Waiting for the URL to expire would block a retry for an hour. Both clients were allowed to write this key, and a promised checksum rules it out.

**A completed upload keeps its key for good**, even after your app deletes the file. One key then never stands for two files, so a late check of one upload cannot delete the file of another. Use a new key for each upload.

**One bucket has one alias.** Taken keys are recorded by alias. With two aliases for a bucket, a rejected upload could delete the verified file of another.

**An unknown type is not compared.** `application/octet-stream` means "unknown", and SeaweedFS replaces it with a type guessed from the key. Comparing the two would delete good files.

**Clocks must be synchronized.** URLs, leases and schedules are times. The machine needs NTP, because the provider checks the times too; a few seconds of difference do no harm.

**Records are kept forever.** Idempotency keys and events stay valid without a time limit. Deleting old rows is not implemented.

### Files in parts

**sous-files completes a multipart upload, not the client.** The check lists the parts and joins them when all are there. Clients never handle ETags, which a browser can read only with an extra CORS rule, and a client that stops after the last part loses nothing. The price is one more request to the bucket for each check.

**A file has at most 1000 parts.** Providers list that many in one answer, and the URLs of all parts fit in one answer of the API, of about 500 KB. Larger files get larger parts, not more of them.

**Parts are deleted before the expiry is recorded.** A crash in between repeats both. The other order could leave parts that nothing deletes. If the bucket refuses the deletion, the upload expires anyway, and the lifecycle rule of the bucket removes the parts.

**Joining may take 10 minutes and may be repeated.** AWS can need minutes for a very large file. After an interrupted check, the next one either joins the parts or learns that they are gone, and then looks for the file.

**Parts that cannot be joined never expire an upload.** Missing parts are a clear "not there". Every other answer is an error of the bucket and postpones the check, as with a single `PUT`.

**An empty file cannot be sent in parts.** Garage refuses an empty part, and an empty file needs none.

## Processing

**A job makes the outputs of one recipe entry.** One failed conversion then does not repeat or hide the others, and each can be retried alone. The price is that every job downloads and examines the file again. The sizes of a thumbnail belong together, so they are one job.

**The recipe is chosen when the upload is created, its jobs when the upload completes.** A wrong name is refused while the caller can still correct it. A job keeps a copy of its recipe entry, so a changed configuration does not affect jobs that exist.

**A pattern stands only for the supported types.** `image/*` includes SVG, which sous-files does not convert. Refusing the pattern for that reason would make everyone list the types, and accepting such files would create jobs that always fail.

**An attempt is counted before the work starts.** A file that crashes its node would otherwise be tried forever. The attempt is given back when its end says nothing about the file: after a failure of the bucket or the disk, when ffmpeg cannot start, and at a shutdown. A job that keeps failing for such a reason is repeated for a day.

**A node that does not know a job leaves it to others.** During a rolling update a newer node may record a kind of job, or an option, that an older one does not know. The older one treats this like a failing bucket.

**Each bucket has its own places for jobs, and all share the slots for ffmpeg.** A bucket that hangs fills only its own places. A bucket has twice as many places as there are slots, so that some jobs transfer files while others convert. More would only collect files on the disk.

**A job has temporary files of its own, and a node locks the directory around them.** The lock ends with the process, however it ends. A starting node deletes the directories without a lock, and so never those of another node on the same machine.

**Outputs have fixed names.** An attempt that was interrupted leaves files behind, and the next one replaces them. Nothing has to look for leftovers in the bucket.

**Dimensions are known only after a job.** Verification decodes nothing, which keeps it fast and safe. Without a recipe, `file.media` therefore stays `null`.

## Images

**A damaged picture fails its jobs.** By default ffmpeg turns a photo that ends too early into one with a gray half. With strict error detection it fails instead. What follows the end of a JPEG, PNG, WebP or GIF image is ignored: phones put a video or a second image there. HEIC and AVIF files have a place for such additions.

**A time limit, a crash and a lack of memory or threads are not blamed on the file.** A busy node can cause them too. A file is `invalid_file` only when it does not start like its format, or when ffmpeg gives up on reading it.

**Nothing is decoded outside the sandbox.** The server itself reads only the size that an image declares, before a decoder needs memory for all pixels, and the structure of the files that ffmpeg made, to add a color profile. Both have limits.

**A color profile is kept, other colors become sRGB.** Phones and cameras describe wide colors with an ICC profile, which every browser understands. Few programs understand the code points that some HEIC and AVIF files have instead. ffmpeg writes no profile into WebP and AVIF, so sous-files adds it itself. A profile of more than 2 MiB is dropped: compressed, it fits into a tiny file, and every thumbnail would carry it. Only a JPEG or PNG made from HEIC or AVIF keeps it, because ffprobe does not tell its size for those.

**One ffmpeg process makes several sizes, up to the allowed number of pixels.** The file is then decoded once. More pixels at once would need more memory than the largest single image.

**Quality is not configurable.** The defaults are those that look like the original at normal size. A setting can follow when somebody needs it.

## Limits

**`429` for one API key, `503` for the node.** When an API key exceeds its own request rate, open requests or waiting uploads, the answer is `429`. When the node or something it needs is at capacity, it is `503`. Load balancers and monitoring treat `503` as a sick node, which one busy API key must not cause. Both carry `Retry-After`. A request counts as open until its answer is sent, because the answer for a large file in parts has half a megabyte.

**Rates are counted per node, waiting uploads in the database.** A shared counter for each request would cost more than the request. The waiting limits are exact across nodes.

## Load

**Writes are committed in groups.** A disk confirms a limited number of commits per second. Each node collects the writes that arrive while the previous commit runs, up to 256, and commits them together. If the database refuses one, the group is repeated without it, so a bad write fails alone. The queue is bounded; when it is full, the answer is `503`.

**Nodes ask for due work every 500 ms.** Work that a node creates itself wakes it at once. The interval matters only for work from other nodes and from the schedule.

## Storage

**sous-files signs requests itself.** Google's create-only header needs Google's variant of Signature V4, which the AWS SDK does not have. The two differ only in names, so one small signer covers every provider. The published examples of both are part of the tests.

**The server uses presigned URLs too.** Its own requests then share the one code path that clients depend on. The exceptions are the two requests that start and join a multipart upload at Google, which accepts a presigned `POST` only for its own resumable uploads. These carry their signature in the `Authorization` header.

**The transfer of a whole file has no time limit, but ends when nothing moves for a minute.** Any limit for the whole transfer would be too short for a large file on a slow connection, or too long for a dead one.

## Webhooks

**The body is stored, not built when sending.** It is written in the transaction that changes the upload, so an event exists exactly when the change does, and every try sends the same bytes.

**Deliveries have no order.** Keeping the order would let one failing event block all later ones.

## Telemetry

**Spans use the OpenTelemetry API directly.** Spans of the `tracing` library would also appear in the JSON logs. Only log messages of sous-files itself are exported, because those of libraries may contain anything.

**TLS uses aws-lc-rs.** rustls has deprecated its other provider, `ring`.
