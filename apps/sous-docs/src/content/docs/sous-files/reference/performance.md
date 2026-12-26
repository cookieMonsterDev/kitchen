---
title: Performance
description: How many requests one node answers, what limits it, and how that was measured.
order: 3
---

One node answers 10,000 requests per second, the target of sous-files, on a machine with 6 processor cores that also runs the load generator. It needs about one of them and 46 MiB of memory. While buckets hang, a node needs more: up to 260 MiB with 10 of them, over TLS and with thousands of files waiting for a check.

## Results

Of all requests, 10% create an upload, 10% report a file for a [check](../api/#ask-for-a-check), and 80% read an upload. Each time is that of the median and of the 99th percentile, in milliseconds. No request was refused.

| Nodes | Requests per second | Read | Create | Report a file | From the report to `upload.completed` | CPU cores of all nodes | Memory of each node |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 1,000 | 2.7 / 4.6 | 28 / 33 | 6 / 11 | 60 / 70 | 0.5 | 44 MiB |
| 1 | 10,000 | 1.6 / 3.6 | 28 / 33 | 6 / 12 | 63 / 74 | 1.1 | 46 MiB |
| 1 | 15,000 | 1.6 / 3.6 | 30 / 38 | 9 / 16 | 72 / 99 | 1.4 | 48 MiB |
| 3 | 1,000 | 2.5 / 4.5 | 27 / 38 | 6 / 17 | 62 / 79 | 0.6 | 29 MiB |
| 3 | 10,000 | 1.6 / 3.3 | 30 / 47 | 9 / 24 | 68 / 92 | 1.3 | 31 MiB |

The bucket and the webhook endpoint answer after 20 ms here. sous-files asks the bucket to create an upload and to check a file, so those times contain the 20 ms.

## PostgreSQL

The results above are those of SQLite. [PostgreSQL](../../guides/hosting/#use-several-machines) lets nodes run on several machines, but is slower: each statement is a round trip, and only one node writes at a time.

| Round trip to PostgreSQL | Nodes | Requests per second | Read | Create | Report a file | From the report to `upload.completed` |
| --- | --- | --- | --- | --- | --- | --- |
| 0.03 ms, on the same machine | 1 | 1,000 | 2.6 / 5.2 | 25 / 32 | 3 / 7 | 46 / 56 |
| 0.03 ms, on the same machine | 1 | 10,000 | 1.7 / 3.9 | 28 / 44 | 6 / 22 | 72 / 115 |
| 0.5 ms, as in one data center | 3 | 1,000 | 3.1 / 6.9 | 32 / 47 | 10 / 26 | 85 / 136 |
| 0.5 ms, as in one data center | 3 | 2,000 | 3.0 / 7.2 | 73 / 141 | 51 / 119 | 270 / 383 |

With 10% of the requests creating uploads, the last row is 200 uploads per second, or 17 million a day. At 300 per second the nodes fell behind. More nodes answer more reads, but do not write more.

## Files that nobody reports

Without a report or a [bucket event](../../guides/bucket-events/), a scheduled check finds the file. The first one runs 30 seconds after the upload was created, and later ones less and less often. Each node starts 50 of them per second for each bucket, so when many files wait, the last one waits longer: of 1,000 files at once, half were found within 39 seconds, and all within 50. The [configuration](../configuration/) has both numbers: `SOUS_FILES_FIRST_CHECK_SECONDS` and `SOUS_FILES_SCHEDULED_CHECKS_PER_SECOND`.

## Limits

- **More nodes are not needed for speed.** Only one can write at a time. Use them to keep [conversions](../../guides/processing/#what-a-video-needs) away from the API, or to go on when a process crashes.
- **Above the target, the confirmation of files falls behind first.** One node still answered 20,000 requests per second, but reported only 1,300 of the 2,000 files that arrived in each. The others wait until the load drops.
- **The webhooks set this limit.** Each file has two of them, and a node sends 128 at the same time. With `SOUS_FILES_MAX_CONCURRENT_DELIVERIES=256`, one node reported all 2,000 files, within 113 / 250 ms.
- **A slow webhook endpoint needs that setting at the target already.** At 10,000 requests per second, files completed within 242 / 425 ms when the bucket and the endpoint took 50 ms, and began to fall behind. When both took 100 ms, 256 webhooks were enough: 223 / 239 ms.
- **A slow bucket matters less.** A node runs 256 checks at the same time for each bucket, with two requests each.
- **Waiting uploads and buckets cost little.** With 200,000 waiting uploads in 20 buckets, one node at 10,000 requests per second created uploads within 29 / 36 ms, and files completed within 69 / 83 ms.
- **A slow disk makes writes slower, not fewer.** On a disk that takes 4 ms to store something for good, at 10,000 requests per second, one node created uploads within 32 / 44 ms, and three nodes within 57 / 137 ms. Files completed within 82 / 102 and 157 / 274 ms.

Conversions are not part of this. [Processing](../../guides/processing/#what-a-video-needs) says how long they take and how much memory they need.

## How it was measured

- **Machine:** MacBook Pro with an Apple M5 and 32 GB of memory. The nodes and the load generator ran together on Linux 7.0, in the virtual machine of Docker Desktop with 6 cores and 10 GB. The numbers for the slow disk are from macOS itself, with the pragmas `fullfsync` and `checkpoint_fullfsync` of SQLite, which make it wait for the disk.
- **Load:** requests start at a fixed rate, also when earlier ones have no answer yet, for 20 seconds after a warm-up of 5, or for 8 to 10 seconds after 2 for 15,000 requests per second, PostgreSQL, and the numbers under *Limits*. The time counts from the moment when a request should have started. The database has 20,000 waiting uploads at the start, or 5,000 for the last two rows of [PostgreSQL](#postgresql), and the API keys have no limits. Scheduled checks are off, except for the files that nobody reports.
- **PostgreSQL:** version 18 with its default settings, in a container of the same virtual machine. The round trip of 0.5 ms was added with `tc netem`.
- **Stand-ins:** the bucket and the webhook endpoint are part of the load generator. The network, a real provider and your backend add their own times.

Run it on your own machine, with nothing else running:

```sh
cargo bench -p sous-files --bench load -- --nodes 3 --rates 1000,10000 --seconds 20
cargo bench -p sous-files --bench load -- --unreported 1000
```

With `SOUS_FILES_DATABASE_URL` it uses an empty PostgreSQL database. The other options are in [`benches/load.rs`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/benches/load.rs).
