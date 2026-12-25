---
title: Performance
description: How fast sous-realtime is, what a connection costs, and how it compares with Centrifugo.
order: 4
---

On the same two CPUs, sous-realtime passes on 2.3 to 19 times as many messages as Centrifugo before it falls behind. An idle connection needs a fifth of the memory, and new connections half the CPU time. At a light load both are fast, and for the slowest messages Centrifugo is sometimes faster.

> These are the results of the first version, which only connects, subscribes and publishes on one node. They will be measured again when the other features exist.

## The goals

| Goal, compared with Centrifugo | Result |
| --- | --- |
| At least 2 times the messages per CPU core | 2.1 to 19.7 times at the highest rate of each server, but only 1.3 to 2.5 times when both get the same load |
| At most half the memory for an idle connection, and less than 10 KB of it in the process | A fifth, with 1.5 KiB in the process |
| The 99th percentile of the latency is not higher at the same load | Lower in every scenario, though for publishers at a light load the ranges overlap |
| At least 1.5 times the new connections per CPU core | 2.2 times |

The first goal is about what a core can do, so the highest rates decide about it. At a lower rate, a server has time to send each message on its own. Most of the CPU time is then the system sending packets, which costs both servers the same. The more there is to do, the more messages sous-realtime sends together.

## The highest rate

How many messages per second each server sustains: all of them arrive, and 99 of 100 within 100 ms. A rate gets a second try, because the machine sometimes pauses for a moment. The results are at most 5% too low.

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers** | | | |
| Messages per second | 53,466 (51,200–53,466) \* | 2,808 (2,690–2,808) | 19.0 |
| Deliveries per CPU second | 27.7 million (26.8–28.6) \* | 1.41 million (1.35–1.41) | 19.7 |
| Latency at this rate, median | 2.19 ms (1.92–5.75) | 18.45 ms (13.05–21.97) | 0.12 |
| Latency at this rate, 99th percentile | 21.63 ms (9.51–63.04) | 63.62 ms (37.34–65.98) | 0.34 |
| **1,000 channels with 10 subscribers each** | | | |
| Messages per second | 90,509 (90,509–94,515) | 39,738 | 2.28 |
| Deliveries per CPU second | 454,356 (454,237–482,191) | 212,913 (212,532–213,214) | 2.13 |
| Latency at this rate, median | 6.78 ms (6.62–8.82) | 2.67 ms (2.67–3.13) | 2.53 |
| Latency at this rate, 99th percentile | 18.77 ms (16.73–86.91) | 31.97 ms (27.98–35.58) | 0.59 |
| **100 channels with 10 subscribers each, who publish the messages** | | | |
| Messages per second | 583,058 | 224,799 (215,269–224,799) | 2.59 |
| Deliveries per CPU second | 3.10 million (3.09–3.10) | 1.15 million (1.09–1.15) | 2.70 |
| Latency at this rate, median | 19.70 ms (14.09–21.15) | 16.40 ms (16.28–17.76) | 1.20 |
| Latency at this rate, 99th percentile | 86.40 ms (75.14–93.44) | 71.94 ms (67.78–81.09) | 1.20 |

\* The load generator was busy too, so sous-realtime may sustain more.

The advantage is large when many messages go to the same client, because sous-realtime combines them into fewer writes. With many small channels there is little to combine, and most deliveries are a packet of their own. The latencies belong to different rates: at its limit, sous-realtime passes on more messages, and some of them wait longer.

## The same load

A light load is a small part of what Centrifugo sustains, a heavy one half to two thirds of it.

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers, 200 messages per second** | | | |
| Latency, median | 437 µs (430–439) | 674 µs (671–684) | 0.65 |
| Latency, 99th percentile | 1.20 ms (0.82–1.35) | 1.64 ms (1.51–1.68) | 0.73 |
| Latency, 99.9th percentile | 5.45 ms (2.40–13.36) | 4.92 ms (2.14–7.87) | 1.11 |
| CPUs used | 0.29 | 0.47 | 0.61 |
| **The same, 1,500 messages per second** | | | |
| Latency, median | 901 µs (897–918) | 3.67 ms (3.48–3.69) | 0.25 |
| Latency, 99th percentile | 2.16 ms (2.12–2.42) | 13.57 ms (13.29–21.66) | 0.16 |
| Latency, 99.9th percentile | 3.02 ms (2.54–3.78) | 21.23 ms (18.27–60.58) | 0.14 |
| CPUs used | 0.79 | 1.97 | 0.40 |
| **1,000 channels with 10 subscribers each, 4,000 messages per second** | | | |
| Latency, median | 32 µs (32–33) | 44 µs (43–44) | 0.73 |
| Latency, 99th percentile | 59 µs (56–64) | 77 µs (70–82) | 0.77 |
| Latency, 99.9th percentile | 4.77 ms (4.14–5.63) | 1.52 ms (0.89–1.75) | 3.14 |
| CPUs used | 0.17 | 0.30 | 0.57 |
| **The same, 20,000 messages per second** | | | |
| Latency, median | 34 µs | 42 µs (42–43) | 0.81 |
| Latency, 99th percentile | 60 µs (57–60) | 1.27 ms (0.48–2.33) | 0.05 |
| Latency, 99.9th percentile | 6.77 ms (5.79–6.80) | 7.39 ms (5.79–12.13) | 0.92 |
| CPUs used | 0.76 | 1.21 | 0.63 |
| **100 channels with 10 subscribers each, who publish 4,000 messages per second** | | | |
| Latency, median | 31 µs (30–31) | 34 µs | 0.91 |
| Latency, 99th percentile | 50 µs (46–65) | 53 µs (52–60) | 0.94 |
| Latency, 99.9th percentile | 1.10 ms (0.32–2.83) | 0.95 ms (0.62–1.11) | 1.16 |
| CPUs used | 0.12 | 0.19 | 0.65 |
| **The same, 140,000 messages per second** | | | |
| Latency, median | 1.41 ms (1.41–1.42) | 9.73 ms (9.61–9.75) | 0.14 |
| Latency, 99th percentile | 3.33 ms (3.32–3.36) | 31.82 ms (30.88–38.98) | 0.10 |
| Latency, 99.9th percentile | 8.72 ms (6.97–13.51) | 48.32 ms (44.96–82.88) | 0.18 |
| CPUs used | 1.47 | 1.89 | 0.77 |

At a light load the slowest thousandth of the messages arrives later from sous-realtime, clearly so with many small channels. Centrifugo needs 1.3 to 2.5 times the CPU time for each delivery.

## Connections

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **20,000 idle connections, each with one subscription** | | | |
| Memory, for each | 5.3 KiB | 25.7 KiB (25.6–26.0) | 0.21 |
| Memory of the process, for each | 1.5 KiB | 21.7 KiB (21.7–22.0) | 0.07 |
| Memory of the system, for each | 3.8 KiB | 3.9 KiB (3.9–4.0) | 0.96 |
| CPU time for each, per second | 0.32 µs (0.30–0.33) | 4.50 µs (3.37–4.67) | 0.07 |
| **Connections that open, subscribe and close** | | | |
| Per second | 98,122 (97,564–98,562) \* | 45,379 (45,321–45,402) | 2.16 |
| Per CPU second | 52,220 (52,197–52,435) \* | 23,295 (23,180–23,298) | 2.24 |
| Latency, 99th percentile | 568 µs (568–579) | 3.48 ms (3.45–3.52) | 0.16 |

\* The load generator was the limit, not the server.

## How it was measured

The [load generator and the comparison](https://github.com/cookieMonsterDev/kitchen/tree/master/apps/sous-realtime/benches) are in the repository. They need only Docker and Rust:

```sh
cargo bench -p sous-realtime --bench compare -- --runs 3
cargo bench -p sous-realtime --bench compare -- --runs 3 --highest-rate --set seconds=5 --set warm-up=2 --set patience=2
```

- **Machine:** an Apple M5 with 10 cores and 32 GB of memory. Docker Desktop runs Linux in a virtual machine with 6 CPUs.
- **Centrifugo:** version 6.10.6, the latest stable release, with its default settings for messages. For idle connections it uses the write buffer pool and small read buffers that its documentation recommends, and collects its garbage before the memory is read. Its license, Apache 2.0, allows publishing results.
- **sous-realtime** has its default settings too, except that a client may send more commands per second. Centrifugo does not limit them by default.
- **Both servers** get 2 CPUs and 4 GB of memory, the same protocol and the same messages with 128 bytes of data in JSON. They run one after another in alternating order, each time in a new container.
- **The load generator** has 2 CPUs of its own. It never sleeps while there are messages, because the server would otherwise pay for waking it. It reports how busy it is, and the results say when it was the limit.
- **Latency** counts from the time when a message should have been sent until a subscriber has it. A server that falls behind cannot hide it by slowing down the generator.
- **The tables** show the median of 3 runs, and the lowest and the highest in parentheses. No message was lost or arrived twice.

### What the numbers do not show

- **Clients are on the same machine.** The CPU time of a write includes the work of receiving it, which clients on other machines would do themselves. Both servers pay it.
- **Only small messages in JSON were measured.** Protobuf, larger messages and other features follow.
- **It is a laptop.** The system can pause the virtual machine for some milliseconds, which shows in the highest latencies of both servers.
- Centrifugo PRO was not measured.
