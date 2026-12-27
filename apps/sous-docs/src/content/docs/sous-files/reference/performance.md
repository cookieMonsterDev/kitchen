---
title: Performance
description: How many requests one node answers, what limits it, and how that was measured.
order: 3
---

One node answers 10,000 requests per second, the target of sous-files, on a machine with 6 processor cores that also runs the load generator. It needs about one of them and 46 MiB of memory. While buckets hang, a node needs more: about 230 MiB with 10 of them, over TLS and with 5,000 files waiting for a check.

## Results

Of all requests, 10% create an upload, 10% report a file for a [check](../api/#ask-for-a-check), and 80% read an upload. Each time is that of the median and of the 99th percentile, in milliseconds. No request was refused.

```chart
{
  "description": "Grouped bar chart of SQLite median latency in milliseconds by node count and requests per second, lower is better. Across 1 to 3 nodes and 1,000 to 15,000 requests per second, reads take 1.6 to 2.7 ms, creates 27 to 30 ms, file reports 6 to 9 ms, and completion 60 to 72 ms. The table below lists every value.",
  "chart": {
    "type": "bar",
    "height": 480
  },
  "plotOptions": {
    "bar": {
      "horizontal": true,
      "barHeight": "85%"
    }
  },
  "title": {
    "text": "Median latency (ms)"
  },
  "subtitle": {
    "text": "SQLite, lower is better."
  },
  "series": [
    {
      "name": "Read",
      "data": [2.7, 1.6, 1.6, 2.5, 1.6]
    },
    {
      "name": "Create",
      "data": [28, 28, 30, 27, 30]
    },
    {
      "name": "Report a file",
      "data": [6, 6, 9, 6, 9]
    },
    {
      "name": "To upload.completed",
      "data": [60, 63, 72, 62, 68]
    }
  ],
  "xaxis": {
    "categories": ["1 node, 1k/s", "1 node, 10k/s", "1 node, 15k/s", "3 nodes, 1k/s", "3 nodes, 10k/s"],
    "title": {
      "text": "milliseconds"
    },
    "max": 80
  }
}
```

```chart
{
  "description": "Grouped bar chart of SQLite 99th percentile latency in milliseconds by node count and requests per second, lower is better. Reads take 3.3 to 4.6 ms, creates 33 to 47 ms, file reports 11 to 24 ms, and completion 70 to 99 ms. The table below lists every value.",
  "chart": {
    "type": "bar",
    "height": 480
  },
  "plotOptions": {
    "bar": {
      "horizontal": true,
      "barHeight": "85%"
    }
  },
  "title": {
    "text": "99th percentile latency (ms)"
  },
  "subtitle": {
    "text": "SQLite, lower is better."
  },
  "series": [
    {
      "name": "Read",
      "data": [4.6, 3.6, 3.6, 4.5, 3.3]
    },
    {
      "name": "Create",
      "data": [33, 33, 38, 38, 47]
    },
    {
      "name": "Report a file",
      "data": [11, 12, 16, 17, 24]
    },
    {
      "name": "To upload.completed",
      "data": [70, 74, 99, 79, 92]
    }
  ],
  "xaxis": {
    "categories": ["1 node, 1k/s", "1 node, 10k/s", "1 node, 15k/s", "3 nodes, 1k/s", "3 nodes, 10k/s"],
    "title": {
      "text": "milliseconds"
    },
    "max": 120
  }
}
```

```chart
{
  "description": "Bar chart of total CPU cores used across all nodes with SQLite, lower is better: 1 node uses 0.5 cores at 1,000 req/s, 1.1 at 10,000, and 1.4 at 15,000; 3 nodes use 0.6 at 1,000 and 1.3 at 10,000. The table below lists every value.",
  "chart": {
    "type": "bar",
    "height": 290
  },
  "plotOptions": {
    "bar": {
      "horizontal": true,
      "barHeight": "65%"
    }
  },
  "title": {
    "text": "CPU cores of all nodes"
  },
  "subtitle": {
    "text": "SQLite, lower is better."
  },
  "series": [
    {
      "name": "CPU cores",
      "data": [0.5, 1.1, 1.4, 0.6, 1.3]
    }
  ],
  "xaxis": {
    "categories": ["1 node, 1k/s", "1 node, 10k/s", "1 node, 15k/s", "3 nodes, 1k/s", "3 nodes, 10k/s"],
    "title": {
      "text": "CPU cores"
    },
    "max": 2
  }
}
```

```chart
{
  "description": "Bar chart of memory used by each node in MiB with SQLite, lower is better: 1 node uses 44 MiB at 1,000 req/s, 46 MiB at 10,000, and 48 MiB at 15,000; 3 nodes use 29 MiB each at 1,000 and 31 MiB each at 10,000. The table below lists every value.",
  "chart": {
    "type": "bar",
    "height": 290
  },
  "plotOptions": {
    "bar": {
      "horizontal": true,
      "barHeight": "65%"
    }
  },
  "title": {
    "text": "Memory of each node (MiB)"
  },
  "subtitle": {
    "text": "SQLite, lower is better."
  },
  "series": [
    {
      "name": "Memory per node",
      "data": [44, 46, 48, 29, 31]
    }
  ],
  "xaxis": {
    "categories": ["1 node, 1k/s", "1 node, 10k/s", "1 node, 15k/s", "3 nodes, 1k/s", "3 nodes, 10k/s"],
    "title": {
      "text": "MiB"
    },
    "max": 60
  }
}
```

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

```chart
{
  "description": "Grouped bar chart of PostgreSQL median latency in milliseconds by node count, requests per second, and database round trip, lower is better. At 0.03 ms round trip on 1 node, completion takes 46 ms at 1,000 req/s and 72 ms at 10,000 req/s. At 0.5 ms round trip on 3 nodes, completion takes 85 ms at 1,000 req/s and 270 ms at 2,000 req/s. The table below lists every value.",
  "chart": {
    "type": "bar",
    "height": 440
  },
  "plotOptions": {
    "bar": {
      "horizontal": true,
      "barHeight": "85%"
    }
  },
  "title": {
    "text": "Median latency, PostgreSQL (ms)"
  },
  "subtitle": {
    "text": "Lower is better; RTT is to PostgreSQL."
  },
  "series": [
    {
      "name": "Read",
      "data": [2.6, 1.7, 3.1, 3.0]
    },
    {
      "name": "Create",
      "data": [25, 28, 32, 73]
    },
    {
      "name": "Report a file",
      "data": [3, 6, 10, 51]
    },
    {
      "name": "To upload.completed",
      "data": [46, 72, 85, 270]
    }
  ],
  "xaxis": {
    "categories": [
      ["1 node, 1k/s", "0.03 ms RTT"],
      ["1 node, 10k/s", "0.03 ms RTT"],
      ["3 nodes, 1k/s", "0.5 ms RTT"],
      ["3 nodes, 2k/s", "0.5 ms RTT"]
    ],
    "title": {
      "text": "milliseconds"
    },
    "max": 320
  }
}
```

```chart
{
  "description": "Grouped bar chart of PostgreSQL 99th percentile latency in milliseconds by node count, requests per second, and database round trip, lower is better. At 0.03 ms round trip on 1 node, completion takes 56 ms at 1,000 req/s and 115 ms at 10,000 req/s. At 0.5 ms round trip on 3 nodes, completion takes 136 ms at 1,000 req/s and 383 ms at 2,000 req/s. The table below lists every value.",
  "chart": {
    "type": "bar",
    "height": 440
  },
  "plotOptions": {
    "bar": {
      "horizontal": true,
      "barHeight": "85%"
    }
  },
  "title": {
    "text": "99th percentile, PostgreSQL (ms)"
  },
  "subtitle": {
    "text": "Lower is better; RTT is to PostgreSQL."
  },
  "series": [
    {
      "name": "Read",
      "data": [5.2, 3.9, 6.9, 7.2]
    },
    {
      "name": "Create",
      "data": [32, 44, 47, 141]
    },
    {
      "name": "Report a file",
      "data": [7, 22, 26, 119]
    },
    {
      "name": "To upload.completed",
      "data": [56, 115, 136, 383]
    }
  ],
  "xaxis": {
    "categories": [
      ["1 node, 1k/s", "0.03 ms RTT"],
      ["1 node, 10k/s", "0.03 ms RTT"],
      ["3 nodes, 1k/s", "0.5 ms RTT"],
      ["3 nodes, 2k/s", "0.5 ms RTT"]
    ],
    "title": {
      "text": "milliseconds"
    },
    "max": 450
  }
}
```

| Round trip to PostgreSQL | Nodes | Requests per second | Read | Create | Report a file | From the report to `upload.completed` |
| --- | --- | --- | --- | --- | --- | --- |
| 0.03 ms, on the same machine | 1 | 1,000 | 2.6 / 5.2 | 25 / 32 | 3 / 7 | 46 / 56 |
| 0.03 ms, on the same machine | 1 | 10,000 | 1.7 / 3.9 | 28 / 44 | 6 / 22 | 72 / 115 |
| 0.5 ms, as in one data center | 3 | 1,000 | 3.1 / 6.9 | 32 / 47 | 10 / 26 | 85 / 136 |
| 0.5 ms, as in one data center | 3 | 2,000 | 3.0 / 7.2 | 73 / 141 | 51 / 119 | 270 / 383 |

With 10% of the requests creating uploads, the last row is 200 uploads per second, or 17 million a day. At 300 per second the nodes fell behind. More nodes answer more reads, but do not write more.

## HTTP/1.1 and HTTP/2

sous-files talks to buckets and to the webhook endpoint over HTTP/1.1. This compares it with HTTP/2, on HTTPS servers that allow 100 requests at a time on an HTTP/2 connection, with a round trip of 30 ms and 20 ms for an answer. One node, medians of 6 runs of 4 seconds each, after a warm-up of 2 and with 5,000 waiting uploads:

| Requests per second | Version | Create | From the report to `upload.completed` | Completed per second | Memory |
| --- | --- | --- | --- | --- | --- |
| 2,000 | HTTP/2 | 56 / 61 | 130 / 138 | 199 | 37 MiB |
| 2,000 | HTTP/1.1 | 57 / 62 | 131 / 141 | 198 | 41 MiB |
| 10,000 | HTTP/2 | 268 / 289 | 3070 / 3189 | 508 | 51 MiB |
| 10,000 | HTTP/1.1 | 57 / 62 | 132 / 160 | 989 | 53 MiB |

At 10,000, the node falls behind with HTTP/2, so files wait longer the longer the load lasts.

The HTTP client alone, medians of 5 runs each:

| What | HTTP/2 | HTTP/2, large files on a second connection | HTTP/1.1 |
| --- | --- | --- | --- |
| Webhooks per second, 256 at a time | 2,867 | 2,833 | 7,253 |
| Small request next to 8 large files | 37 / 62 | 31 / 34 | 31 / 34 |
| The same, with 0.1% of the packets lost | 130 / 272 | 31 / 35 | 31 / 34 |
| The same, when the files fill a network of 1 Gbit/s | 71 / 101 | 48 / 57 | 175 / 736 |
| Speed of the 8 files together | 1.5 Gbit/s | 1.7 Gbit/s | 8.3 Gbit/s |

The speed over HTTP/2 is what the default flow-control windows of the client and the test server allow: a few megabytes for each round trip. Larger windows were not measured.

HTTP/1.1 is clearly worse in one case, when large files fill the network. [Another machine for conversions](../../guides/hosting/#use-several-machines) avoids that. Otherwise it costs slightly more time and memory at a low load, and more memory while buckets hang: with 10 of them, HTTP/2 needed about 150 MiB.

The HTTPS server and the round trip, made with `tc netem`, are not part of the benchmark below.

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
- **Load:** requests start at a fixed rate, also when earlier ones have no answer yet, for 20 seconds after a warm-up of 5, or for 8 to 10 seconds after 2 for 15,000 requests per second, PostgreSQL, and the numbers under *Limits*. The time counts from the moment when a request should have started. The database has 20,000 waiting uploads at the start, or 5,000 for the last two rows of [PostgreSQL](#postgresql), and the API keys have no limits. Scheduled checks are off, except for the files that nobody reports. Telemetry is off.
- **PostgreSQL:** version 18 with its default settings, in a container of the same virtual machine. The round trip of 0.5 ms was added with `tc netem`.
- **Stand-ins:** the bucket and the webhook endpoint are part of the load generator. The network, a real provider and your backend add their own times.

Run it on your own machine, with nothing else running:

```sh
cargo bench -p sous-files --bench load -- --nodes 3 --rates 1000,10000 --seconds 20
cargo bench -p sous-files --bench load -- --unreported 1000
```

With `SOUS_FILES_DATABASE_URL` it uses an empty PostgreSQL database. The other options are in [`benches/load.rs`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/benches/load.rs).
