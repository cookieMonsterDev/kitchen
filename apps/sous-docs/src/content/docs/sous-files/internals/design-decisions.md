---
title: Design decisions
description: Choices that are not obvious from the code of sous-files, with the reason for each.
order: 1
---

Choices that are not obvious from the code, with the reason for each.

## Database

**SQLite is the default, and PostgreSQL the choice for several machines.** With SQLite the service runs without a database server, but all nodes must be on one machine.

**Each query exists once.** It uses only what both databases understand, and the driver is chosen at startup. What differs is in [`engine.rs`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/src/store/engine.rs): how to connect and how to start a transaction. Only the migrations and the query for the events of several API keys exist twice. The tests run against both.

**MySQL is not supported.** It has no `RETURNING`, no partial indexes and no `ON CONFLICT`, on which the queues, the held keys and the creation of uploads rely, so it would need its own queries.

**Times are Unix milliseconds, flags are 0 or 1, and structured values are JSON in text columns.** SQLite has no types of its own for them, and PostgreSQL stores the same.

**With PostgreSQL, too, only one transaction writes at a time.** Each one first takes an advisory lock, for which all nodes queue. Everything that a transaction reads then stays true until it ends: the limits for waiting uploads, who holds a key, and which job of a file was the last. Without the lock, each of these would need locks of its own, and transactions that hold several writes would block each other. The price is [throughput](../../reference/performance/#postgresql), because every statement of a write is a round trip. A transaction takes no more writes after a quarter of a second, so that the turn of the next node comes soon.

**Every transaction of a running node has a time limit.** A server that fails, or a network that drops everything, sends no error, and the system would wait for many minutes. A node gives up after 10 seconds and closes the connection. PostgreSQL would go on with a query, so it ends each statement of a read after the same time. When a node disappears during a write, PostgreSQL ends its transaction after 5 seconds, so that the others can write.

**A connection to PostgreSQL is only tested after a second without use.** A test takes a round trip, as long as most queries themselves. When the server restarts under load, the queries that take a connection right after that fail, like those that are running, and clients repeat them. For the same reason the writer keeps its connection from one transaction to the next.

**New uploads take one statement.** It checks the limits for waiting uploads and whether the key and the idempotency key are free, and creates the upload. Only if it creates nothing do further statements find out why, or take the key over from an upload that expired.

**Work queues are time columns.** Uploads (for checks), jobs, deletions and events (for deliveries) each have `due_at`, and so has the search for [old records](#retention). A row may be taken once that time has passed. Taking a row sets a lease token and moves the time to the end of the lease; renewing moves it again. When a node crashes, the row becomes due by itself.

**A node writes through one connection.** Only one can write at a time. Queueing in the process is fair and cheap, while competing connections would wait and fail with `SQLITE_BUSY`.

**With SQLite, a node pauses for a millisecond between transactions, and asks every millisecond for its turn.** Nodes that share the file cannot queue: they poll for the lock. Next to a busy node without this pause, another one waited up to 10 seconds. SQLite itself polls less and less often, up to every 100 ms. With three busy nodes on a disk that takes 4 ms to store something, one write in a hundred then waited 1.5 seconds; with equal chances for all, it is a tenth of that.

**Triggers count the waiting uploads.** Counting the rows for each new upload took a millisecond with 50,000 of them, during which nothing else could be written. A trigger cannot be forgotten by a query, and an older version of sous-files keeps the numbers right too.

**SQLite is built with two options of its own**, in [`.cargo/config.toml`](https://github.com/cookieMonsterDev/kitchen/blob/master/.cargo/config.toml). By default it counts its memory under a lock for the whole process, for which all connections wait, and it plans a statement again whenever a bound value may change the plan. `SQLITE_DEFAULT_MEMSTATUS=0` and `SQLITE_ENABLE_QPSG` turn both off. One node then answered 30,000 requests per second instead of refusing a third of them. The price is that a query must write out a value from the condition of a partial index, as in `holds_key = 1`, instead of binding it.

**SQLite moves its WAL into the database in small steps.** After a certain number of pages, a commit also copies them, and the next writes of the same node wait for that. With 250 pages instead of the default of 1000, on a database with 500,000 uploads, the 95th percentile of writes was 3 ms faster, and the median almost half a millisecond slower. 100 pages were about the same on a fast disk, but much slower on a slow one, where 250 made no difference. Copying on a connection of its own was only faster while the WAL grew without limit.

**SQLite keeps its small cache and does not map the file into memory.** The system already caches the file, so neither made requests faster, also with 500,000 uploads. A larger cache exists once for each of the 17 connections, and with a mapped file, a read error of the disk would end the process.

**Older versions accept newer migrations.** During a rolling update an old node may restart after a new one has migrated. Startup therefore ignores migrations it does not know, and each migration must keep the previous version working.

**Each migration is committed on its own.** With PostgreSQL, nobody can read a table after an `ALTER TABLE` until the transaction ends. In a transaction for several migrations, the tables of the first ones would stay locked until the last one is done. It can also end in a deadlock: a request that reads an upload has read one table and waits for another one, while the migration holds that and waits for the first. So a migration for PostgreSQL may keep readers from one table at most, and should do that last. When a migration fails, those before it stay, and the next start goes on with it. Only one node changes the database at a time, and looks before each migration at which ones are left. Another one that starts meanwhile stops after 60 seconds.

**Events have the API key of their upload, for the queue of each webhook.** A node looks for the events of each API key by an index that begins with it. With 100,000 due events for a webhook that hangs, the worker of another one took its events in 0.02 ms with SQLite and 0.1 ms with PostgreSQL if it had 2 API keys, and in 2 and 7 ms if it had 1200. Looking the API key up in the upload instead reads all that wait for others, which took 60 ms with PostgreSQL. An older node does not know the column, so triggers fill it in for its events.

**The query for the events of several API keys differs between the databases.** It takes the oldest events of all of them together. PostgreSQL would read and sort everything that is due for these API keys, so it gets a limit for each one with `LATERAL`, which SQLite does not have. SQLite stops by itself when an API key has no older event left. One query of plain `UNION`s worked for both, but took 17 and 46 ms with 1200 API keys.

**The index of an API key contains `due_at + 0` instead of `due_at`.** With the plain column, PostgreSQL chose the index of all due events when its statistics were old or most events had the same API key, and read 100,000 events of others in 45 ms. An expression that only one index has leaves it no such choice.

**Existing events and jobs get their API key in two migrations.** Nothing can be written while one runs. So 0003 changes only the events that are not delivered yet, because the queues need no others. With a million finished and 100,000 waiting events, it took 0.9 seconds with SQLite and a second with PostgreSQL. All events would have taken 3.8 and 7.5 seconds. 0004 accepts that wait for the finished events and for all jobs, because a [list](#lists) without them would hide what is old, and nobody could tell. Filling them in later, next to other work, would leave the lists incomplete for that time, and need code that every later version has to keep.

**During a long migration, other nodes answer with errors instead of waiting.** With 1.5 million uploads and jobs and 4.4 million events, 0003 and 0004 together took a minute and a half with SQLite, and ten seconds more with PostgreSQL. A write of another node fails after 5 seconds. With SQLite, reads go on. With PostgreSQL, a request that reads an upload needs `events`, which 0003 locked for a second, and `jobs`, which 0004 locked for about 15 seconds. It fails after 10. 0004 changes `jobs` last, because it would otherwise lock that table for the whole time.

## Docker image

**ffmpeg is compiled from source.** That pins the exact version by checksum, leaves out networking, and enables only the formats sous-files supports, so an untrusted file reaches little parser code. The codec libraries come from the pinned Debian release and receive its security updates when the image is rebuilt.

**AVIF uses libaom.** SVT-AV1 failed on images of 65 pixels and smaller, could not write alpha, and was slower on a 12-megapixel still.

## Sandbox

**ffmpeg runs in a sandbox that sous-files sets up itself.** A new sous-files process limits itself and then becomes ffmpeg. This needs no extra rights, so it works in a default Docker container, and it costs less than a millisecond. Landlock decides about files. A filter of system calls (seccomp) decides about everything else: ffmpeg has no network and cannot reach other processes or start new ones, so killing it leaves nothing behind.

**The filter lists what is allowed.** A list of what is forbidden is never complete. With one, a hijacked ffmpeg could still slow down the node, open the database to other users and leave shared memory behind. The price is that a new version of ffmpeg, a codec or the C library can need a call that is not on the list. It then gets the answer of a kernel that does not know the call. Most programs can handle that, and otherwise the conversion fails, so run the end-to-end tests after such an update.

**The memory limit counts reserved memory.** Linux can also limit only the memory that a program uses. But that limit forgets memory that is made read-only, so a hijacked ffmpeg could take all of the machine. The price is that ffmpeg needs a higher limit than the memory it uses, and that its threads share one heap, which makes images of very many tiles slower.

**Landlock is optional, seccomp is not.** Not every kernel has Landlock. Without it, a hijacked ffmpeg could copy the database and mounted secrets into its output, or destroy them, so a node logs a warning when it starts. Without seccomp a node refuses to process files. This happens when Docker on an ARM Mac emulates the `amd64` image.

**A node hides its environment.** It can hold secrets, and ffmpeg runs as the same user. An init process in front of the node, as from `docker run --init`, has a readable copy, which only Landlock protects.

## Uploads

**The bucket is the only proof.** The completion call, bucket events and the schedule all lead to the same check, so a false signal proves nothing, and a lost one costs only time while the upload is waiting. Many signals for large files can delay the large files of others, so an app asks once for each upload. Only a clear "not there" from the bucket expires an upload. An error of the bucket postpones the check, however long it lasts. For files in parts, what counts as an error depends on the [provider](#files-in-parts). Only an upload that has already expired is given up after a day of errors, until the next signal.

**A failed check is repeated soon, a check without a file ever later.** After an error of the bucket the next check follows after a second, then after two, up to 15 minutes. While the file is just not there, the wait grows with the age of the upload. A check that crashes its node is repeated when its lease ends, without a limit: it reads only the first bytes of a file and its checksum, and decodes nothing.

**Each bucket has its own places for checks.** A bucket that hangs would otherwise fill the places of all others. Of its 256 places, 32 may read files of more than 16 MiB to the end for a checksum. Further checks of such files are repeated after 5 seconds, so that large files do not stop the rest.

**A check reads a file only when that can change the result.** The bucket reports the size and the type without a read, and at Azure also that nobody can read the file, so a file that fails there is rejected at once. The first bytes are read only if some contents would contradict the promised type, which is never so for `application/octet-stream` or `application/json`. When a checksum has to be computed for a file of up to 16 MiB, one request gets the whole file for both. For a larger one there are two requests, so that wrong contents are rejected even while all 32 places are taken.

**A file read as a whole must have the reported size before its contents count.** Something between a node and the bucket, such as a proxy, can answer with a page of its own. Judging that would reject, and so delete, a good file, so the check is repeated instead.

**A file with several problems is rejected for the first of them:** `unreadable`, then the size, the type, the contents and the checksum. Even a checksum that the bucket reports is compared only after the contents: when a web page was sent as a picture, that explains more than another checksum.

**A new upload asks the bucket about its key first.** Not every provider refuses to replace a file, and a client should learn about a taken key before it sends gigabytes. The price is one request to the bucket for each new upload. If there is a file, the database is asked once more, because the same request may have succeeded in the meantime and its client has sent the file.

**A rejected file is deleted twice.** Its presigned URL still works until it expires, so a client could store the file again. Providers look at the expiry only when a request starts, so a slow one can end long after it. The second deletion therefore runs a minute after the grace period, which exists for such requests. The same rule holds for cancelled and deleted uploads, whose URLs are no different. A new upload can take the key of a rejected one in between, which cancels the second deletion.

**A URL can outlive its upload.** After a rejection, a new upload can take the key while the old URL still works, and the file sent to that URL is then verified as the new one. Waiting for the URL to expire would block a retry for an hour. Both clients were allowed to write this key, and a promised checksum rules it out.

**A completed upload keeps its key for good**, even after its file or its [record](#retention) is deleted. One key then never stands for two files, so a late check of one upload cannot delete the file of another. Use a new key for each upload.

**One bucket has one alias.** Taken keys are recorded by alias. With two aliases for a bucket, a rejected upload could delete the verified file of another.

**An unknown type is not compared.** `application/octet-stream` means "unknown", and SeaweedFS replaces it with a type guessed from the key. Comparing the two would delete good files. Only at Azure are they compared, because its URLs do not enforce the type: a client could otherwise store HTML under this promise.

**Clocks must be synchronized.** URLs, leases, schedules and the periods of [retention](#retention) are times. The machine needs NTP, because the provider checks the times too; a few seconds of difference do no harm.

**Records are kept forever by default.** Idempotency keys and events then stay valid without a time limit. Only a new run of a recipe [replaces rows](#files-that-are-processed-again), those of its jobs. [Retention](#retention) is a choice, because each record that goes takes something away.

### Imports

**An import is recorded only when its file has been verified, as a completed upload.** Until then nothing exists that a node could act on. An upload that waits for its file would be rejected by the next check if the file did not fit, and then deleted, also by an older node that knows nothing about imports. A new status could not prevent that either, because older nodes fail on it. The request therefore does all the work while the client waits, and one transaction stores the upload, its jobs and its events. After a crash, or when the client loses the answer, there is either nothing or a completed upload, and the same request finds out which.

**An import only reads the bucket.** It asks for the properties and the first 512 bytes of the file, and for a list of what is under `<key>.outputs/`. The tests check that a bucket sees nothing but reads, whatever fails.

**Whether another upload has the key is decided first, without the bucket.** Otherwise the answer would tell an API key about the file of another one, or advise it to move away the outputs of an upload. The transaction decides it again. When an import is refused for another reason, the database is asked once more, because the same request may have succeeded in the meantime, and its jobs have stored outputs.

**A file with something under its `<key>.outputs/` is refused.** Jobs would overwrite these files, and a deletion of the upload would remove them, although nobody has said that they belong to it. The price is one more request for each import.

**The key passes to an import like to a new upload, except when the bucket kept a rejected file.** That file still belongs to its upload. An import by another API key would get download URLs for it, and the owner could no longer delete it. Only after the owner has deleted it can another file at the key be imported. In all other cases the import cancels the second deletion of a rejected upload, so no other upload can delete the file later. A file that is stored at the key of a rejected upload before its import can still be deleted by that second deletion. The imported file may therefore be one that the client of the rejected upload stored again, which is accepted, because after a refused import the second deletion would also delete a file that your backend itself put there.

**A type that says nothing is not compared.** Many tools store files as `application/octet-stream`, and S3 itself uses `binary/octet-stream`. Others store something like `png`. A comparison would keep such files out for good, because sous-files does not change the type of a stored file. The caller has to name the type, and the first bytes must not contradict it. An invalid type with a `/` is still compared: a browser would run a file stored as `image/png,text/html` as a page.

**An imported file is deleted a second time only if an earlier upload had its key.** The second deletion is for a presigned URL that still works, and an import has none. The end of its grace period is therefore recorded as long past, which an older node understands too. When the key comes from a rejected upload, its URL may still work, and the import has cancelled its second deletion. The import then takes over the end of that grace period. It is only looked at after a request to delete the import, because a completed upload is in no queue.

**Imports have no limit of their own.** One is a few short requests to the bucket, like a new upload, and never reads a whole file. The [rate limit](../../reference/configuration/#api-keys) of the API key, its share of the places of a node and the limit of 30 seconds for each request hold for both. They do not count as waiting uploads, because nothing waits.

### Deletions

**A deletion has no status of its own.** Older nodes fail on a status they do not know, and one such row would stop a whole batch of their work. A cancelled upload is therefore `rejected` with a code of its own, and a deleted one stays `completed` and gets a `deleted_at`.

**The file of a cancelled upload is deleted like that of a rejected one.** An older node can do that too during a rolling update, but it leaves the parts to the lifecycle rule of the bucket, and the file too if the bucket keeps rejected files. A check that is running loses its lease and cannot record its result. It may still be joining the parts, so the deletion starts when that lease would have ended, and the last one runs after the longest time that joining may take. The key is free after the first deletion, so parts that the provider is still joining can become a file at the key of a newer upload. That is verified like any other file, so where joining [refuses to replace a file](../../guides/storage/#multipart-uploads), at worst the newer upload is rejected and has to be repeated. Elsewhere, a join that outlasts its lease can also replace the file of a newer upload that has completed. Holding the key back would instead block each retry after a cancellation for at least 11 minutes, although a join is rarely running at that moment.

**A deletion never guesses that a file belongs to the upload.** A file that stays costs a little money, while a file that somebody else has stored at the key since cannot be brought back. The database therefore records which rejected files were kept, because the bucket may have another `keep_rejected` by now. Without that record, a rejected upload only gets its `deleted_at`. An expired upload had no file at the end of its grace period, so cancelling it only deletes its parts, and at once: the queue for checks would also delete the file.

**Completed uploads are deleted through a table of their own.** An older node takes a completed upload from the queue for checks and drops it, so a deletion there would be lost without a trace.

**Outputs are found by listing the bucket.** The database knows only the playlists of a stream, not its segments, and nothing about the files of an attempt that failed. The files are deleted one by one, eight at the same time. A request for many files at once has another form at Azure than at S3, so it can follow when somebody needs it.

**The files are deleted when no job can store more.** A node notices only when it renews its lease that a job was taken away, and may store files until then. If a job was running, the deletion therefore starts one lease after the request. The time at which the lease of the job ends does not help: a node that has lost the database works on past it until its next renewal. Deleting the original at once would need a second round for the outputs, and `upload.deleted` would come no earlier. An older node may start a job again after that, which leads to another round. One gap remains: a node that cannot reach the database for longer, but can reach the bucket, may still finish an upload of outputs, and those stay in the bucket.

**A deletion is repeated until it succeeds.** Giving up would leave files that somebody wanted to be gone, and nobody would look for them. It costs one request to the bucket every 15 minutes, and a warning in the log. An answer to a listing that sous-files does not fully understand counts as a failure, never as an empty folder.

**Keys with `.` or `..` between slashes are skipped, not deleted.** In a URL, `cat.png.outputs/../dog.png` means `dog.png`, a file of somebody else. sous-files never stores such keys, so these are not outputs, and an error would repeat forever. The log only counts them.

### Retention

**Each kind of record has its own setting, and all are off.** Without its event, a delivery cannot be repeated. Without a failed upload, a request that a client repeats very late creates another upload. Without a completed one, sous-files can no longer sign downloads of the file, process it or delete it. Who accepts the first may not accept the last.

**Nothing goes before it is over.** A row stays while it is due or leased, while a file has to be deleted or was kept by the bucket, and while an upload has a job, an event or a deletion that has not ended. A status that this version does not know counts as not ended. The transaction that deletes a row tests all of this again, because an event can be redelivered or a file processed after the row was found. All writes take turns, so nothing can happen in between.

**A period counts from the last thing that happened.** An upload stays while it has a young event, and takes its events along when it goes. An event can therefore be redelivered for the shorter of the two periods. There is no column for the end of a delivery, so an event counts from its creation, and the shortest period is longer than the tries of a delivery. As long as a presigned URL works, a client can store a file with it, so an upload also counts from the end of the grace period after that.

**The key of a completed upload stays behind.** Its file is usually still in the bucket, and that alone would refuse a new upload. But when somebody removes only the original, its outputs remain. A new upload at the key would overwrite them, and its deletion would delete them. Another API key could also import the file and then delete it. Pruning therefore moves the bucket and the key to a small table. A trigger leaves out a new upload with such a key, so an older node obeys too: for it, the key is simply taken. The price is one search in this table for each new upload. On the machine named below, with two million used keys, recording an upload took 25.6 µs instead of 25.3 with SQLite, and 36 µs instead of 30 with PostgreSQL.

**A request can meet a record that goes at that moment.** Reads that need several queries see one moment, and what is written later finds the row or not. The answer is then the same as a moment later, such as `404`. Only a repeated import needs a rule of its own: it finds the earlier upload, and then reads it with its jobs. If the upload is gone by then, the key is taken.

**One node looks for old records, once a day.** A row in the database says when the next round is due, and it has a lease like all other work. Several nodes and restarts therefore do not repeat a round. A time further ahead than a round can set it comes from a wrong clock, and counts as due. Otherwise nothing would be deleted until then. If a node stops in the middle, another one goes on at once, or after a crash when the lease ends. Two nodes that did the same work would do no harm, because each row can only be deleted once.

**A round goes in small steps.** It looks at 100 records at a time, deletes up to 200 rows in one transaction, and rests four times as long as each step took. The API gets the database in between, and the busier it is, the longer the rests are. When the records of one API key cannot be deleted, the round goes on with those of the next, and starts again after 5 minutes.

**An upload with many rows is taken away from its API key first.** An upload that was processed thousands of times has thousands of events and requests, too many for one transaction. If these went in steps, and a client repeated a request to process the upload whose idempotency key was already gone, the recipe would run again. So the first step puts the ID of the upload in the place of its API key. No node, old or new, finds the upload for a client then, its key in the bucket stays taken, and a later round finds what an interrupted one left. Its jobs and events have an API key of their own, so they stay in the lists until they are deleted, but a retry or redelivery of them answers `404`. The first step still has to look at all events of the upload. With a million of them, all writes waited 0.2 to 0.3 seconds for it. If a round stops after this step, and the setting is then turned off or gets a longer period, the upload stays as it is: its owner gets `404`, and its key is taken. It only goes once it is older than a period that is set again.

**The first round slows down the slowest requests a little.** We measured it with a million old uploads, each with a job and two events. That is a database of about 3 GB, which fitted into the memory. The machine was a MacBook Pro with an Apple M5, on which the node, the load generator and PostgreSQL 18 in Docker ran together.

| | Requests per second | Half of the new uploads created within | 99% within | The same without a round |
| --- | --- | --- | --- | --- |
| SQLite | 5,000 | 25 ms | 48 ms | 25 ms and 30 ms |
| PostgreSQL | 1,000 | 25 ms | 41 ms | 25 ms and 34 ms |

No request was refused. Larger steps would be faster, but the API would wait longer for each, above all when the rows have to come from the disk: for 50 uploads SQLite then read about 120 pages in the transaction, and for 100 about 420.

**Old rows are found without a new index.** An index on the end of each upload or event would make every write slower, for a search that runs once a day. IDs start with the time, and the indexes for [lists](#lists) are sorted by them. A round walks through these from the oldest row to the first that is too young. The price is that it looks again at rows that stay, such as rejected uploads whose file the bucket kept. On the same machine, a round took less than a minute for a million of those.

### Downloads

**sous-files signs downloads only for its own uploads.** An endpoint for any bucket and key would also sign files that were never verified, that were rejected but kept, or that belong to another API key. Files that were stored without sous-files must be [imported](#imports) first.

**An output must be recorded.** Its key is compared with those in the database, and nothing is derived from its beginning. Under `<key>.outputs/` there can also be files of a failed attempt, and in a URL `cat.png.outputs/../dog.png` means `dog.png`. The segments of a stream are not recorded, so they get no URLs. A URL for each would be no help either, because a player finds them through the playlist.

**The API key must still have the bucket and the prefix.** Everything else about an old upload stays possible without them. But a download hands out the bytes, and whoever takes a bucket away from an API key expects that to end.

**Only a completed upload has downloads.** The answer for every other status is one code, `upload_not_completed`, because the caller can do nothing else about it. A deleted upload is refused from the moment of the request, although its files may exist for a little longer.

**The URL names the verified version if the provider has one.** Some providers let a client [replace a file](../../guides/storage/#without-create-only-uploads) after the check. An ETag could protect the others only as a signed header, which a link in a browser cannot send.

**Headers that a provider does not document are signed anyway.** Several lists of parameters lack [some of them](../../guides/storage/#download-urls), but that does not prove that the provider ignores them: the one of Ceph has none of the three, but its source code supports them all. A refusal would take away what may work. The price is that a header can have no effect, or that the provider refuses the URL, so the caller has to try it.

**A name is written twice if it has to be.** The simple form of `Content-Disposition` can carry only ASCII, and browsers disagree about quotes, backslashes and `%` in it. These characters become `_` there, and the exact name follows in the form of RFC 8187, which every current browser prefers. Line breaks and other control characters are refused, and so are slashes.

**Nothing about a download is recorded.** Signing needs no request to the bucket and no write to the database, so it is as fast as reading an upload. The URL appears only in the answer, never in a log or in telemetry. sous-files does not pass on the bytes itself: that would make a node the bottleneck of all downloads.

### Files in parts

**sous-files completes a multipart upload, not the client.** The check joins the parts when all are there. Clients never handle ETags, which a browser can read only with an extra CORS rule, and a client that stops after the last part loses nothing. The price is one more request to the bucket for each check.

**A file has at most 1000 parts.** Providers list that many in one answer, and the URLs of all parts fit in one answer of the API, of about 500 KB. Larger files get larger parts, not more of them.

**Parts are deleted before the expiry is recorded.** A crash in between repeats both. The other order could leave parts that nothing deletes. If the bucket refuses the deletion, the upload expires anyway, and the lifecycle rule of the bucket removes the parts.

**A new multipart upload is aborted only when it is certain that no upload was stored for it.** When a commit fails, its connection breaks or its answer takes too long, the database may have stored the upload, or may still do so, and looking it up proves nothing. The repeated request then returns the stored upload, and its URLs have to work. The check of that upload joins or aborts the multipart upload later. If nothing was stored, an empty multipart upload stays until the lifecycle rule of the bucket removes it. Nobody has its URLs, so it never gets parts. With SQLite on a full disk, a write fails only at the commit, so each repeated request leaves another one until there is space again.

**Joining may take 10 minutes and may be repeated.** AWS can need minutes for a very large file. Azure gives up after one minute, and so does sous-files there. After an interrupted check, the next one either joins the parts or learns that they are gone, and then looks for the file.

**Only a clear refusal to join the parts can expire an upload.** At S3 that is a part that is missing or too small, or a taken key. The parts are deleted when the upload expires, so nothing else may count. Azure has too many codes for this, but keeps the parts, so a later check can still join them. There, every `400`, `409` and `412` counts if the key has no file, even one with a cause that nobody foresaw. The log has its code at the level `debug`. Every other answer is an error of the bucket and postpones the check, as with a single `PUT`.

**An empty file cannot be sent in parts.** Garage refuses an empty part, and an empty file needs none.

## Bucket events

**A token is enough, signatures are not checked.** SNS, Event Grid, Pub/Sub and B2 each sign in their own way, with keys that would have to be fetched or configured. The token only keeps strangers from causing work: an event starts a check, and the bucket decides.

**Every reading of a key is tried.** S3 encodes keys like a form, Azure as part of a URL, and Ceph sends them as they are, although its events look like those of S3. Not every sender documents what it does. A wrong reading at worst starts a check that finds no file. All readings together cost one query.

**An unknown body is refused, an unknown kind of event is not.** The error shows a wrong setup in the monitoring of the sender. Events about deleted files are normal and need no answer that causes a retry.

**All senders together have half of the request slots.** The token is in the URL of some, so it can leak. Whoever has it must not be able to stop the API.

**A request without a token gets `401`, one with a wrong token `404`.** SNS sends the password in its URL only after a `401`. All aliases answer alike, so nobody learns which buckets exist or accept events.

**sous-files confirms a subscription of SNS itself.** Otherwise it would have to log a URL that contains a secret, for somebody to open. It is the only request to an address from outside, so it needs the right token, goes only to `https://sns.<region>.amazonaws.com` (or `.com.cn`), and follows no redirect.

## Processing

**A job makes the outputs of one recipe entry.** One failed conversion then does not repeat or hide the others, and each can be retried alone. The price is that every job downloads and examines the file again. The sizes of a thumbnail belong together, so they are one job.

**The jobs of an upload do not share its file.** Sharing would save little time: 3 GB take 24 seconds at 1 Gbit/s, and an hour of video [at least 9 minutes to convert](../../guides/processing/#what-a-video-needs). The file would stay on the disk for hours until the last job, or be needed on another node, and a hijacked ffmpeg could change it for the other jobs. A node would download it once instead of once per job, but an upload has few jobs, so that traffic is not worth the risk.

**The recipe is chosen when the upload is created, its jobs when the upload completes.** A wrong name is refused while the caller can still correct it. A job keeps a copy of its recipe entry, so a changed configuration does not affect jobs that exist.

**A pattern stands only for the supported types.** `image/*` includes SVG, which sous-files does not convert. Refusing the pattern for that reason would make everyone list the types, and accepting such files would create jobs that always fail.

**An attempt is counted before the work starts.** A file that crashes its node would otherwise be tried forever. The attempt is given back when its end says nothing about the file: after a failure of the bucket or the disk, when ffmpeg cannot start, and at a shutdown. A job that keeps failing for such a reason is repeated for a day. A hijacked ffmpeg can cause a full disk to get these attempts, but whoever sent its file could also just send more files.

**A node that does not know a job leaves it to others.** During a rolling update a newer node may record a kind of job, or an option, that an older one does not know. The older one treats this like a failing bucket. That works only within a class: a node never takes the job of a class that it does not know, and cannot answer a retry of it. A new kind of job therefore gets an existing class. Recipes are different: a node could not create a job that it does not know, so it does not start with such a recipe. That is why [all nodes are upgraded first](../../guides/hosting/#upgrade).

**Each bucket has its own places for jobs, and all share the slots for ffmpeg.** A bucket that hangs fills only its own places. A bucket has twice as many places as there are slots, so that some jobs transfer files while others convert. More would only collect files on the disk.

**A job has temporary files of its own, and a node locks the directory around them.** The lock ends with the process, however it ends. A starting node deletes the directories without a lock, and so never those of another node on the same machine.

**Outputs have fixed names.** An attempt that was interrupted leaves files behind, and the next one replaces them. Nothing has to look for leftovers in the bucket.

**A job stores up to eight files at the same time.** With a bucket that answers after 50 ms, six thumbnails of a photo were ready after 0.5 seconds instead of 0.8. Each file is read in small pieces, so eight need about 14 MiB more memory than one, whatever their size. A playlist waits for the files that it names, so a player never looks for one that is not there yet.

**Dimensions are known only after a job.** Verification decodes nothing, which keeps it fast and safe. Without a recipe, `file.media` therefore stays `null`.

**A probe is a job like the others.** Its attempts, events and retries are the same, and only the outputs are missing. It takes the slots of the jobs that make images, because it decodes as little as they do and should not wait for an encoder.

**A probe refuses what other jobs would refuse.** An app can then use it to decide about a file. For a video or audio file it therefore has the limits of a conversion, although it does not need them. A GIF is the exception: it has the limits of an image, and is mostly shown as one, so its conversion to video can still fail. ffprobe reads little more than the headers of such files and of HEIC and AVIF images, so a probe also decodes one picture or, without a picture, a little sound. Decoding everything would take minutes for a long video, and keep the slot from other jobs. One readable picture or sound is enough, because a recording can start with something unreadable, such as pictures before the first key frame. The price is that a video without any key frame is decoded until its end or the time limit.

### Files that are processed again

**A new run replaces the job of the same name and uses its folder again.** The URLs of the outputs then stay the same, which is what an app with thousands of stored URLs needs. A folder for each run would need a rule for when the old one is deleted. The price is that a [CDN may serve old files](../../guides/processing/#process-files-again).

**A job that has not ended is never replaced.** Two runs would write into one folder at the same time, and the files that remain could be a mix of both. Waiting in the database instead would need a second state for a job, which older nodes do not know. One gap remains, as for [deletions](#deletions): a node that has lost the database, but not the bucket, may still store files of a run that another node has ended since.

**The new job is a new row with an ID of its own.** A node records a result by the ID of the job and its lease, so a result of the old run can never appear in the new one. A receiver of webhooks can tell the runs apart too. The old result is gone from the database, but the events about it remain.

**Files that the new run does not make stay in the bucket.** Deleting them would break URLs that are still in use, and sous-files does not know them all: only the playlists of a stream are recorded. The deletion of the upload finds them [by listing the bucket](#deletions).

**`file.ready` is about the upload, not about a run.** A receiver can therefore replace what it knows with the latest event, and needs no rule for runs.

**The requests have a table of their own for their `Idempotency-Key`.** One upload can be processed many times, so the key cannot be in its row. An older node never reads the table. It does not know the endpoint and answers `404`, and runs the new jobs like all others, because their rows are no different.

## Images

**A damaged picture fails its jobs.** By default ffmpeg turns a photo that ends too early into one with a gray half. With strict error detection it fails instead. A video with a few wrong frames is still worth watching, so it is converted as it is. What follows the end of a JPEG, PNG, WebP or GIF image is ignored: phones put a video or a second image there. HEIC and AVIF files have a place for such additions.

**A time limit, a crash and a lack of memory or threads are not blamed on the file.** A busy node can cause them too. A file is `invalid_file` only when it does not start like its format, or when ffmpeg gives up on reading it.

**Nothing is decoded outside the sandbox.** sous-files itself reads only the size that an image declares, before a decoder needs memory for all pixels, and the structure of the files that ffmpeg made, to add a color profile. Both have limits.

**sous-files compares the pixels with the limit, and ffmpeg gets a little room.** ffmpeg rounds the width up to a multiple of 64 or less, depending on the processor, before it compares. With the same limit, it refused pictures just below it, which then seemed to be damaged. The headers of a file can be wrong, so ffmpeg never decodes more than an eighth above the limit, whatever they say. That is enough for the rounding of every width from 504. A narrower picture near the limit can still seem to be damaged. For a picture far below the limit, ffmpeg keeps the whole limit: it needs more than the size of the picture for a small MPEG-4 video.

**The tiles of a HEIC or AVIF image may cover twice the limit, and always 4 million pixels.** The last ones extend beyond the picture, so a photo just below the limit needs more than that. They do not shrink with the limit: macOS stores 1949x513 as tiles that cover 2048x1024. Without any limit, a file could crop a tiny picture out of a huge one.

**ffprobe may read a HEIC, AVIF or video file of any size.** With the limit, it cannot tell the size of a larger picture, and the file would seem to be damaged. For some files, such as AVIF, it decodes the first frame. Its memory is limited like that of a conversion.

**A color profile is kept, other colors become sRGB.** Phones and cameras describe wide colors with an ICC profile, which every browser understands. Few programs understand the code points that some HEIC and AVIF files have instead. ffmpeg writes no profile into WebP and AVIF, so sous-files adds it itself. A profile of more than 2 MiB is dropped: compressed, it fits into a tiny file, and every thumbnail would carry it. Only a JPEG or PNG made from HEIC or AVIF keeps it, because ffprobe does not tell its size for those.

**One ffmpeg process makes several sizes, up to half the allowed number of pixels.** The file is then decoded once. More pixels at once would need more memory than the largest single image, because the filters still make the last sizes while the first is encoded.

**`cover` makes only squares.** Avatars and grids need them, and one number for each size is enough. Another shape would need a second setting, which can follow when somebody needs it. The square is cut from the upright picture, so a turned photo keeps its center.

**The filters of an image end before its encoders.** With `-frames:v 1`, ffmpeg keeps the decoded picture and every step of the filters in memory until the encoders are done. The filter `trim` lets go of them, which saves almost 2 GiB for some of the largest pictures. It comes before all other filters, and ffmpeg does not start them again for another size. A file whose pictures change their size therefore still gives one picture. When a turned video does so before the time of its poster, and not at a key frame, the poster shows the first picture.

**libaom looks for repeated parts only in small pictures.** It does so when a picture has few colors, like a screenshot. An AVIF of text without smooth edges is up to 3.6 times larger without it. But it needs up to 120 bytes for each pixel, and twice that with transparency, which is a picture of its own in the file. That is three times as much as everything else. It is therefore allowed up to two fifths of the allowed number of pixels, or one fifth with transparency. With the defaults, that is enough for a 5K screenshot or a scanned page. These take about 30 seconds instead of one. Smooth text and resized pictures came out the same with and without it.

**Every encoder of an image gets one thread.** The largest pictures leave little room in the memory limit, although four threads needed no more of it in measurements. More would help only while cores are idle. With the default of two jobs at once, on 6 cores, four threads made eight photos of 12 megapixels into AVIF in 2.2 seconds instead of 4.0. With a job for each core, they were not faster.

**One scale of quality stands for the scales of all encoders.** A recipe can then change its format and keep its `quality`. The scale is that of WebP. The values for JPEG and AVIF were chosen by the similarity of three photos to their originals (SSIM), which is close to that of WebP in every row. Those between the rows are on straight lines:

| `quality` | JPEG (`-q:v`) | WebP (`-quality`) | AVIF (`-crf`) |
| --- | --- | --- | --- |
| 1 | 31 | 1 | 58 |
| 10 | 20 | 10 | 54 |
| 30 | 11 | 30 | 46 |
| 50 | 7 | 50 | 38 |
| 80 | 3 | 80 | 26 |
| 100 | 1 | 100 | 4 |

80 is the default, because it looks like the original at normal size. 100 is not without loss: AVIF files nearly double between 4 and 1, and hardly look better. If you need every pixel, use PNG.

**`quality` is refused where it changes nothing or is not supported.** PNG has no loss, and video and audio have a quality that fits every player and small servers. Whoever sets it there expects an effect, so the node does not start.

## Video and audio

**Each format has its own list of decoders.** It holds what devices, browsers and editors write into that format. No other decoder converts it, so a file cannot reach a rare one by naming its codec. The small parsers that split a track into frames run before ffmpeg looks at the list, so they are not limited.

**ffprobe may use the decoders of every format for a video or audio file.** It opens one for each track and gives up when it may not, so one track that no job needs, such as cover art, would make the whole file unreadable. It decodes at most the first frames, and only when the header leaves something out.

**An unsupported codec is `invalid_file`.** A retry makes no sense, and a code of its own would not change what a client does.

**A header is believed only as far as it is safe.** Reading it takes milliseconds in a file of any size. The whole file is read when the header has no duration or frame rate, always for MP3, whose duration ffprobe guesses from the first frames, and before a file is refused for its frame rate: for recordings of a browser, ffprobe can guess 1000 frames per second. Nothing is decoded for it.

**An image of a video falls back to the start of the video.** ffmpeg skips damage at the chosen place and takes the next readable frame, but there may be none: the picture can end before the sound does, or be damaged from there on. In a long video with a single key frame, reaching the frame can take longer than the time limit, because all frames before it must be decoded.

**Pixels become square by growing.** The HTML standard asks the same of browsers, and no detail is lost.

**sous-files sets the color matrix of HD itself.** ffmpeg's decoders for VP8 and Motion JPEG ignore what the file says, and ffmpeg takes a video that says nothing for SD. The colors are then visibly wrong. When the file says nothing, sous-files goes by the size, as players do. The primaries of SD video are treated as sRGB: they are close, and converting them would also change the brightness.

**Video is encoded with constant quality and a limit.** A fixed bit rate would waste space on simple videos and spoil difficult ones. The limit keeps a noisy video from becoming larger than its original, and makes the bandwidth in a playlist true.

**H.264 uses the preset `veryfast`, VP9 the mode `realtime`.** A small server must be able to do it. For VP9, the mode `good` took 2.5 to 5.5 times as much CPU for a picture that measured the same, and saved 6 percent of the size.

**Every encoder, decoder and filter graph gets four threads.** With one for each core, the memory of a run would depend on the machine, and a limit that works on a laptop would fail on a server.

**The frame rate becomes constant.** The control of the bit rate and the segments of a stream need that. With changing times between frames, ffmpeg also gave a recording with a pause near its end a wrong duration. ffmpeg guesses the rate from the first seconds. When those are slower than the rest, or the times of the frames say nothing about the rate, sous-files chooses it instead: a video with a slow start lost up to 70% of its pictures, and a recording that is mostly still up to 80% of its motion. To recognize the latter, it reads the times of the frames, without decoding them. If no second has far more frames than the average one, as in the video of a phone, the average is right. Otherwise the video gets 60 frames per second, or the highest allowed rate if that is lower.

**Sound that loses quality anyway becomes stereo.** Not every player can handle surround sound in AAC or Opus, and MP3 has no more than two channels.

### Streams

**One run of ffmpeg makes all resolutions.** It decodes the video once, and the key frames are at the same times everywhere, so a player can change between any segments.

**The sound goes through one filter graph.** With one for each resolution, ffmpeg 9.1 often stopped forever in a video of 40 seconds: if a decoder feeds several graphs, its scheduler wakes only the first one. For the same reason no other job may feed one track into several graphs.

**Picture and sound of a stream both last as long as the file.** Every segment needs both. A browser plays only where it has them, and where the picture had ended, ffmpeg put all of the remaining sound into the last segment, with a wrong duration in the playlist. So silence and a repeated picture fill what is missing. For that, ffmpeg opens the file twice, once for each. With one input, it kept everything it had made of the picture in memory while it looked for the rest of a sound that had ended: 2 MB for each second of video.

**A stream has at least 10 frames per second.** ffmpeg cuts the sound where it writes the first frame of a segment, which is up to two frames too early. In a recording of slides with a frame every five seconds, that is more than a segment.

**Sound is encoded once for each resolution.** ffmpeg cannot put one encoded track into several of them. A playlist only for the sound would avoid it, but more players have trouble with that, and encoding sound is cheap.

**sous-files writes the playlists itself.** In the master playlist, ffmpeg leaves out the frame rate, and lists nothing at all for a video of less than half a second. The other playlists are written again from the durations in those of ffmpeg, so that a hijacked ffmpeg cannot send players to another address.

**A stream is checked before it is stored.** ffmpeg ignores errors when it writes segments, and ends successfully on a full disk, so sous-files looks for the end of every segment. A stream that is not complete counts as an attempt, unless the disk is full. It may also not have more segments than its duration allows, play longer, or have more than twice the bytes: a hijacked ffmpeg could otherwise fill the bucket with files that take no space on the disk.

## Limits

**`429` for one API key, `503` for the node.** When an API key exceeds its own request rate, open requests or waiting uploads, the answer is `429`. When the node or something it needs is at capacity, it is `503`. Load balancers and monitoring treat `503` as a sick node, which one busy API key must not cause. Both carry `Retry-After`. A request counts as open until its answer is sent, because the answer for a large file in parts has half a megabyte.

**Rates are counted per node, waiting uploads in the database.** A shared counter for each request would cost more than the request. The waiting limits are exact across nodes.

## Load

**Writes are committed in groups.** A disk confirms a limited number of commits per second. Each node collects the writes that arrive while the previous commit runs, up to 256, and commits them together. If the database refuses one, the group is repeated without it, so a bad write fails alone. The queue is bounded; when it is full, the answer is `503`.

**Nodes ask for due work every 500 ms.** Work that a node creates itself wakes it at once. The interval matters only for work from other nodes and from the schedule.

**Only the worker with new work wakes up.** Each bucket has a worker for its checks, one for its deletions and one for each class of jobs, and each webhook has one for its deliveries. If all of them woke up whenever any work became due, each would write to the database to look for work, and a node with many buckets would mostly find none. A worker that is already as busy as it may be does not wake up, or ask every 500 ms, until some of its work ends.

**An outage of the database is one event for the whole node.** Every worker asks for work every 500 ms and fails, so a line for each failure would hide everything else in the log. All workers report to one place instead, which [logs](../../guides/telemetry/#when-the-database-fails) the beginning, a reminder every 5 minutes and the end.

**An outage is over when work can be taken and no worker has failed for 30 seconds.** Asking for work can take 15 seconds to fail, so the success of one worker proves little while others still wait for an answer. A database that fails every second would also begin a new outage each time. The price is that an outage of only one kind of work lasts until that works again, and that the last line comes at least 30 seconds late, or later while all workers are busy and do not ask. The length in it is right, because it ends with the first success after the last failure.

## Storage

**sous-files signs requests itself.** Google's create-only header needs Google's variant of Signature V4, which the AWS SDK does not have. The two differ only in names, so one small signer covers every provider. The published examples of both are part of the tests.

**sous-files uses presigned URLs too.** Its own requests then share the one code path that clients depend on. The exceptions are the two requests that start and join a multipart upload at Google, which accepts a presigned `POST` only for its own resumable uploads. These carry their signature in the `Authorization` header.

**The transfer of a whole file has no time limit, but ends when nothing moves for a minute.** Any limit for the whole transfer would be too short for a large file on a slow connection, or too long for a dead one.

**S3 and Azure are two adapters behind one `Bucket`.** S3 and its relatives differ in names and small habits, which one table covers. Azure has another signature, other headers and no multipart uploads. The rest of sous-files does not know which of the two a bucket uses. Reading, storing and the time limits are shared, because they are plain HTTP.

**Azure is used with an account key.** It is one secret, like at S3, and Azurite accepts it. A key from Microsoft Entra ID could be limited, and could sign the headers of an upload, but it expires after at most a week, so sous-files would have to request new ones all the time. The check finds what the URL does not enforce.

**A file that Azure is still copying is refused.** The right to create a file also allows a client to start a copy. Azure then shows a file that is empty or has only zeros, and fills it later. Confirming it would let the client swap the content after the check. Waiting for the end could take days. A file with an expiry time is refused for the same reason: once it is gone, its URL could store another one at the confirmed key.

**Azure's URLs may create a file but not write one.** The right to write would also replace a verified file. Azure accepts the right to create for the parts of a file only since version 2026-04-06 of its API, so sous-files signs with that version. Azurite 3.38.0 does not know this yet and refuses the parts. A URL that works there would let a client replace its file after the check, so the tests sign the parts themselves instead.

**sous-files signs its own requests to Azure like those of clients.** Each gets a signature for one file and one right, valid for 15 minutes. The other way, a signature in the `Authorization` header, would be a second signer to maintain.

**The parts of an upload to Azure have a random name.** Azure keeps parts with the key of the file, not with an upload, so parts of an expired upload are still there when the next one takes the key. The random name keeps them apart. sous-files makes it up itself, and stores it with the content type in place of the ID that S3 gives a multipart upload. The check does not list the parts before it joins them: a client can send so many of its own that the list has megabytes. It asks Azure to join them, which fails while one is missing.

**Parts at Azure are not deleted.** Azure has no request for it. An empty file stored and deleted at the key would remove them, but it could take the key from a file that is just arriving. Azure deletes the parts itself after a week.

**One limit for every `PUT` of a client to Azure.** Azure allows 5000 MiB for a whole file and 4000 MiB for a part. Clients get 4000 MiB for both, because one number is easier to explain. The outputs of jobs are always whole files and may have 5000 MiB.

## Connections

**All requests of a node use HTTP/1.1, also where HTTP/2 is offered.** With HTTP/2, all requests to a host share one connection, on which servers often allow only 100 at a time. Checks and webhooks need more, and large files delayed the small requests on it. [Both were measured](../../reference/performance/#http11-and-http2). The price is a connection for each request at the same time: more memory while buckets hang, and slower small requests when large files fill the network of the node. Telemetry has a client of its own, but uses HTTP/1.1 too.

**Large files do not have a client of their own.** With HTTP/2, that would keep them away from the small requests, but not lift the limit for checks and webhooks.

**At most 256 idle connections are kept for each host.** That is how many checks of a bucket run at the same time. Without a limit, a burst left up to 3.7 times as many connections as it had requests, each an open file.

**A dead connection is noticed within a minute.** Joining the parts of a file can take minutes in which nothing is sent. The system probes a silent connection every 15 seconds, so a network on the way does not forget it. When no answer comes, the request ends after about 30 seconds on Linux and a minute elsewhere, instead of its limit of 10 minutes.

## Webhooks

**The body is stored, not built when sending.** It is written in the transaction that changes the upload, so an event exists exactly when the change does, and every try sends the same bytes.

**Deliveries have no order.** Keeping the order would let one failing event block all later ones.

**Each webhook has a worker of its own.** It has its own places for open requests, and looks only for the events of its API keys. With one worker for all, a receiver that hangs would soon take every place, and the events for others would wait behind its own. The price is that each webhook can add as many open requests as the setting allows, and asks the database for work every 500 ms.

**An API key names a webhook, instead of having a URL and secrets.** Several API keys can then share one, as they do while the secret of an API key is replaced, and its signing secrets are rotated in one place.

**The database does not store where an event goes.** The API key of the upload and the configuration decide it for every try. A stored URL would send waiting events to an endpoint that was replaced. A stored name would do the same after an API key has moved to another webhook.

**Events of a removed API key wait once a webhook is named.** Their data belongs to one service, and nothing in the configuration says any more to which. The default webhook could be that of another one. Without named webhooks, there is only one receiver, so it still gets them.

## Lists

**A list looks at no more than 2,000 rows for a page.** Every filter with an index of its own would slow down each new upload, for lists that somebody reads now and then. So only the status and the IDs have one. The other filters compare the newest 2,000 rows that are left, and the cursor then goes on after them. That took 2 ms, and with 1.5 million uploads that did not fit in memory 10 to 24 ms. The price is that a page can be short or empty although more follow.

**The four indexes cost some of the speed of writes.** `uploads_list` is in the way of every new upload: at 20,000 requests a second with SQLite, half of them took 33 ms without it and 1 to 2.5 ms more with it. At 10,000 a second, and with PostgreSQL, the difference was too small to measure. `uploads_external_id` has only the uploads with an external ID, and SQLite worked 15% longer to create one of those. `jobs_list` and `events_list` do not affect new uploads, but what follows: SQLite worked 2% longer to complete an upload with a job, and 7% longer to finish that job. Indexes of only what failed would be cheaper. But then an API key with few uploads among many would get one empty page after the other, and cursors with the IDs of others.

**One API key reads at most 4 lists at a time at each node.** A node has 16 connections for reads. With 10,000 rows for a page and no such limit, 100 lists a second, the default rate of an API key, took all of them when the uploads did not fit in memory. Other API keys and `/health/ready` then waited 4 seconds or got `503` with SQLite, and waited 2 seconds with PostgreSQL. With both limits, they waited a millisecond.

**Lists that overlap keep SQLite from reusing its WAL.** It can start again at the beginning of that file only when nobody reads from it. At 400 lists a second, the file grew to 15 MB in 15 seconds with 10,000 rows for a page, and stayed below 2 MB with 2,000. The limit of 4 lists does not prevent this: an API key with a much higher rate than the default that lists without a pause lets the file grow until it stops.

**The status comes before the ID in the indexes.** What somebody looks for is often what failed, a few rows among millions. An index without the status would find them only by reading all others. A list of every status takes the newest rows of each one and merges them.

**Jobs have the API key of their upload too**, like [events](#database). It never changes, so a copy cannot become wrong. Without it, the newest jobs could only be found through all uploads of the API key: with a million of them, SQLite took half a second to a second for one page. A trigger adds it to the jobs that an older version of sous-files creates.

**A cursor is the ID of an item, not a position.** IDs begin with the time of their creation, so the next page starts at the same place, however many items were created in the meantime. It is encoded, so that its content can change without breaking a client that reads it.

## Telemetry

**Spans use the OpenTelemetry API directly.** Spans of the `tracing` library would also appear in the JSON logs. Only log messages of sous-files itself are exported, because those of libraries may contain anything. The code that it shares with the other apps of the repository logs nothing, and hands what went wrong to sous-files.

**The waiting work is read every 30 seconds.** OpenTelemetry asks for the value of a gauge in a function that cannot wait for the database, so a node keeps the last numbers for it. Finished work costs nothing, because it is not in the indexes that are read: with a million finished uploads, jobs and events each, a reading for two buckets took 0.1 ms with SQLite and 2 ms with PostgreSQL. With another million of each waiting, it took 83 ms with SQLite, and 0.2 to 0.4 seconds with PostgreSQL. At every 30 seconds, that is little even then, and new enough for the default of one export a minute.

**Work that failed is not in the queue.** Its `due_at` is the time of its next try, so it is not late. A queue then shows one thing, whether the nodes keep up, and its numbers come from the index in which workers look for work. For the same reason, events that wait for an API key that is not configured are not in it: no worker takes them. The price is that a bucket that refuses everything leaves its queue empty. The outcomes of checks and jobs show that. Only events have a number for everything that is not done: their tries go on for three days, up to 6 hours apart.

**Every node measures every queue, whatever its role.** If only the nodes that do the work reported it, the queue of jobs would disappear together with the last node that runs them. The metrics are gauges, although a size is mostly an up-down counter in OpenTelemetry, because the sum of nodes that share a database means nothing.

**After a failed reading, a node exports no numbers instead of the last ones.** An old number looks like a queue that does not change, and a zero like an empty one. A gap is what monitoring services can alert on. A node that stops does the same at once, because it may work on its last jobs for minutes while others empty the queues.

**TLS uses aws-lc-rs.** rustls has deprecated its other provider, `ring`.

## Configuration

**Problems of the configuration never quote a value**, because it can be a misplaced secret. They name the setting, the line or the entry, and what was expected there. The only names from the setting that they contain are those of buckets, keys, webhooks, recipes and jobs.
