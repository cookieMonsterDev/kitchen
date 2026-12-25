---
title: Performance
description: How fast sous-realtime is, what a connection costs, and how it compares with Centrifugo.
order: 4
---

On the same two CPUs, sous-realtime passes on 2.1 to 20 times as many messages as the free version of Centrifugo before it falls behind. An idle connection needs about a fifth of the memory, and a new one half the CPU time. With two nodes and many small channels, the advantage shrinks to 1.1 to 1.4 times, and Redis has more to do. At a light load both are fast.

## The goals

| Goal, compared with Centrifugo | Result |
| --- | --- |
| At least 2 times the messages per CPU core | Reached on one node, with 2.2 to 20 times at the highest rate of each server. Missed with two nodes and small channels, where it is 1.3 times |
| At most half the memory for an idle connection, and less than 10 KB of it in the process | Reached: about a fifth, with 2.0 KiB in the process |
| The 99th percentile of the latency is not higher at the same load | Reached for messages, except for many small channels at a light load with Protobuf: 84 µs instead of 75, though the ranges overlap. Missed for [activity](#activity), which sous-realtime delays on purpose: 152 ms instead of 0.1 ms |
| At least 1.5 times the new connections per CPU core | Reached: 2.2 times |

The first goal is about what a core can do, so the highest rates decide about it. When both servers get the same load, sous-realtime does 1.0 to 2.6 times as much with the same CPU time. At a lower rate, a server has time to send each message on its own. Sending packets is then a large part of the work, and neither server can avoid it. The more there is to do, the more messages sous-realtime sends together.

The tables show the median of 5 runs, with the lowest and the highest in parentheses. The ratio is sous-realtime divided by Centrifugo. Above 1 is better for messages, deliveries and connections that a server manages, and below 1 for everything else, also for what each client receives in [Activity](#activity).

## The highest rate

How many messages per second each server sustains: all of them arrive, and 99 of 100 within 100 ms. A rate gets a second try, because the machine sometimes pauses for a moment. The results are at most 5% too low, except where the load generator was the limit.

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers, at the highest rate** | | | |
| Messages per second | 57,327 (54,660–57,327) \* | 2,872 | 20.0 |
| Deliveries per CPU second | 28.8 million (27.6–29.0) \* | 1.44 million (1.44–1.45) | 19.9 |
| Latency at this rate, median | 1.64 ms (1.49–2.23) \* | 23.82 ms (18.80–33.31) | 0.07 |
| Latency at this rate, 99th percentile | 16.88 ms (4.74–48.16) \* | 74.37 ms (57.18–96.70) | 0.23 |
| **1,000 channels with 10 subscribers each, at the highest rate** | | | |
| Messages per second | 91,102 (86,862–91,102) | 39,825 (39,825–41,770) | 2.29 |
| Deliveries per CPU second | 457,008 (434,413–457,761) | 209,302 (207,579–209,806) | 2.18 |
| Latency at this rate, median | 7.49 ms (6.76–7.72) | 3.56 ms (2.79–34.46) | 2.11 |
| Latency at this rate, 99th percentile | 18.46 ms (15.51–27.31) | 35.90 ms (26.05–87.49) | 0.51 |
| **100 channels with 10 subscribers each, who publish the messages, at the highest rate** | | | |
| Messages per second | 513,521 (489,621–538,585) | 245,874 (245,872–257,874) | 2.09 |
| Deliveries per CPU second | 2.71 million (2.61–2.87) | 1.25 million (1.24–1.30) | 2.18 |
| Latency at this rate, median | 18.73 ms (10.69–34.17) | 20.57 ms (19.34–22.09) | 0.91 |
| Latency at this rate, 99th percentile | 56.13 ms (30.13–83.52) | 85.82 ms (80.00–88.77) | 0.65 |

\* The load generator was busy too, so the server may do better.

The advantage is largest in one large channel, where all clients get the same messages and sous-realtime puts many of them into one write. In 1,000 small channels, a client gets less than 100 messages per second, so there is less to combine. In the 100 busy channels, each message goes to only 10 clients, so to take in the messages is a larger part of the work. The latencies belong to different rates.

## The same load

A light load is a small part of what Centrifugo sustains, a heavy one half to two thirds of it.

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers, 200 messages per second** | | | |
| Latency, median | 455 µs (444–481) | 681 µs (673–705) | 0.67 |
| Latency, 99th percentile | 826 µs (796–836) | 1.56 ms (1.32–2.28) | 0.53 |
| Latency, 99.9th percentile | 1.35 ms (1.31–1.82) | 2.56 ms (2.06–16.02) | 0.53 |
| CPUs used | 0.29 | 0.47 (0.47–0.50) | 0.62 |
| **One channel with 1,000 subscribers, 1,500 messages per second** | | | |
| Latency, median | 988 µs (954–1,005) | 3.72 ms (3.55–4.02) | 0.27 |
| Latency, 99th percentile | 2.33 ms (2.28–2.37) | 13.47 ms (12.87–86.72) | 0.17 |
| Latency, 99.9th percentile | 2.50 ms (2.37–3.14) | 19.44 ms (17.26–118.85) | 0.13 |
| CPUs used | 0.76 (0.74–0.78) | 1.98 (1.97–1.98) | 0.38 |
| **1,000 channels with 10 subscribers each, 4,000 messages per second** | | | |
| Latency, median | 34 µs (33–36) | 44 µs (43–45) | 0.77 |
| Latency, 99th percentile | 63 µs (53–160) | 80 µs (71–113) | 0.79 |
| Latency, 99.9th percentile | 233 µs (152–1,582) | 366 µs (219–1,128) | 0.64 |
| CPUs used | 0.19 (0.18–0.19) | 0.30 (0.29–0.31) | 0.61 |
| **1,000 channels with 10 subscribers each, 20,000 messages per second** | | | |
| Latency, median | 36 µs (36–37) | 43 µs (42–43) | 0.84 |
| Latency, 99th percentile | 62 µs (60–96) | 466 µs (218–1,061) | 0.13 |
| Latency, 99.9th percentile | 3.18 ms (0.15–4.88) | 3.87 ms (2.01–4.39) | 0.82 |
| CPUs used | 0.81 (0.79–0.82) | 1.23 (1.22–1.24) | 0.66 |
| **100 channels with 10 subscribers each, who publish the messages, 4,000 messages per second** | | | |
| Latency, median | 31 µs | 35 µs (34–35) | 0.89 |
| Latency, 99th percentile | 47 µs (45–69) | 53 µs (50–59) | 0.89 |
| Latency, 99.9th percentile | 124 µs (102–698) | 176 µs (145–1,527) | 0.70 |
| CPUs used | 0.13 (0.12–0.13) | 0.19 (0.19–0.20) | 0.66 |
| **100 channels with 10 subscribers each, who publish the messages, 140,000 messages per second** | | | |
| Latency, median | 1.37 ms (1.35–1.40) | 9.70 ms (9.23–9.83) | 0.14 |
| Latency, 99th percentile | 3.31 ms (3.30–3.35) | 31.38 ms (28.05–41.66) | 0.11 |
| Latency, 99.9th percentile | 4.45 ms (3.62–5.33) | 50.75 ms (40.90–77.38) | 0.09 |
| CPUs used | 1.52 | 1.88 (1.88–1.92) | 0.81 |

Centrifugo needs 1.2 to 2.6 times the CPU time. With small channels, the ranges of the slowest messages mostly overlap, so there the difference may be chance.

## Connections

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **20,000 idle connections, each with one subscription** | | | |
| Memory, for each | 5.8 KiB | 25.9 KiB (25.6–25.9) | 0.22 |
| Memory of the process, for each | 2.0 KiB | 21.9 KiB (21.7–22.0) | 0.09 |
| Memory of the system, for each | 3.8 KiB | 4.0 KiB (3.9–4.0) | 0.95 |
| CPU time for each, per second | 0.34 µs (0.32–0.36) | 4.70 µs (4.43–5.06) | 0.07 |
| **Connections that open, subscribe and close** | | | |
| Per second | 99,798 (98,541–99,918) \* | 45,294 (45,122–45,593) | 2.20 |
| Per CPU second | 49,953 (49,349–50,033) \* | 23,208 (23,143–23,291) | 2.15 |
| Latency, 99th percentile | 617 µs (615–779) \* | 3.44 ms (3.42–3.48) | 0.18 |

\* The load generator was busy too, so the server may do better.

## A reconnect storm

All clients lose their connection at once. When they come back, each one gets the messages that it has missed.

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **1,000 channels with 10 subscribers each, 1,000 messages per second, and all clients come back after 5 seconds** | | | |
| Time until a client is back, median | 73.92 ms (73.34–74.30) \* | 182.53 ms (159.36–199.29) | 0.40 |
| Time until a client is back, 99th percentile | 100.73 ms (99.20–101.18) \* | 252.54 ms (242.81–293.63) | 0.40 |
| Time until the last is back | 101.18 ms (99.58–101.63) \* | 253.18 ms (243.46–294.14) | 0.40 |
| CPU time for each client | 18 µs \* | 46 µs (45–53) | 0.39 |
| Highest memory of the process | 36.2 MiB (34.2–38.0) \* | 331.7 MiB (307.3–355.2) | 0.11 |

\* The load generator was busy too, so the server may do better.

Real clients come back over a longer time, because the SDKs wait for a random moment.

## Presence

Clients subscribe and unsubscribe, and the server keeps track of who is there. Meanwhile, a backend asks for it. The latency of a change is the time until the client has the answer to its own command. The others in the channel are not told, because neither server does that by default.

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **200 channels with 20 subscribers each, 4,000 of them come or go per second, and the server API is asked 2,000 times** | | | |
| Latency of a change, median | 20 µs (20–21) | 26 µs | 0.77 |
| Latency of a change, 99th percentile | 30 µs (30–87) | 52 µs (48–67) | 0.58 |
| Latency of `presence`, median | 27 µs (27–28) | 30 µs | 0.90 |
| Latency of `presence`, 99th percentile | 39 µs (36–133) | 48 µs (45–67) | 0.81 |
| Latency of `presence_stats`, median | 20 µs (19–20) | 35 µs | 0.57 |
| Latency of `presence_stats`, 99th percentile | 28 µs (28–102) | 54 µs (49–68) | 0.52 |
| CPUs used | 0.06 | 0.14 (0.13–0.14) | 0.42 |

## Activity

The free version of Centrifugo has no activity, so clients publish it themselves. The servers [do not do the same](#how-activity-is-compared).

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **1,000 channels with 20 subscribers each, 5 of them active, 1,000 steps per second** | | | |
| Messages to a client per second | 0.55 | 1.05 | 0.53 |
| Bytes to a client per second | 94 | 157 | 0.60 |
| Time until others know that it began, median | 126.27 ms (126.02–126.46) | 59 µs (59–62) | 2,140.2 |
| Time until others know that it began, 99th percentile | 151.55 ms (151.29–151.68) | 114 µs (93–144) | 1,329.4 |
| CPUs used | 0.05 | 0.13 (0.12–0.13) | 0.37 |

sous-realtime sends half as many messages, but others know about an eighth of a second later, because it [collects changes](../../guides/activity/#rules) for 100 to 150 milliseconds and sends them together.

## Two nodes with Redis

Each message passes through Redis, which costs both servers time. In small channels, that is a large part of the work: at 20,000 messages per second, both need the same CPU time.

Centrifugo is better in some points. Redis has less to do for it, because sous-realtime sends [each message on its own](../../internals/design-decisions/#several-nodes) and so needs up to 3.8 times the CPU time in Redis at the same load. Besides activity, two medians are clearly lower too: that of `presence`, and that of messages which clients publish at a light load.

### Highest rate with two nodes

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers, at the highest rate** | | | |
| Messages per second | 29,664 (28,284–29,664) | 4,584 | 6.47 |
| Deliveries per CPU second | 17.5 million (16.4–17.6) | 2.37 million (2.36–2.38) | 7.41 |
| Latency at this rate, median | 1.46 ms (1.34–1.67) | 4.46 ms (4.41–5.16) | 0.33 |
| Latency at this rate, 99th percentile | 14.66 ms (10.67–98.05) | 56.80 ms (41.79–88.83) | 0.26 |
| CPUs used by Redis | 0.23 (0.22–0.23) | 0.03 | 6.80 |
| **1,000 channels with 10 subscribers each, at the highest rate** | | | |
| Messages per second | 43,620 (41,589–43,620) | 30,843 | 1.41 |
| Deliveries per CPU second | 260,825 (252,210–263,097) | 198,100 (197,844–198,787) | 1.32 |
| Latency at this rate, median | 184 µs (153–193) | 2.61 ms (0.46–14.46) | 0.07 |
| Latency at this rate, 99th percentile | 83.39 ms (36.64–88.06) | 58.56 ms (25.97–67.01) | 1.42 |
| CPUs used by Redis | 0.36 (0.35–0.38) | 0.17 (0.17–0.18) | 2.05 |
| **100 channels with 10 subscribers each, who publish the messages, at the highest rate** | | | |
| Messages per second | 120,520 (114,912–120,520) | 105,374 | 1.14 |
| Deliveries per CPU second | 723,346 (689,293–724,439) | 560,425 (556,026–566,358) | 1.29 |
| Latency at this rate, median | 4.34 ms (4.15–4.40) | 8.35 ms (7.13–11.92) | 0.52 |
| Latency at this rate, 99th percentile | 7.48 ms (7.46–16.99) | 74.62 ms (40.35–95.55) | 0.10 |
| CPUs used by Redis | 0.40 (0.39–0.40) | 0.17 (0.17–0.18) | 2.33 |

### Same load with two nodes

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers, 200 messages per second** | | | |
| Latency, median | 512 µs (487–523) | 660 µs (653–670) | 0.78 |
| Latency, 99th percentile | 893 µs (849–2,291) | 1.30 ms (1.21–2.12) | 0.69 |
| Latency, 99.9th percentile | 3.27 ms (1.40–7.89) | 3.60 ms (2.12–25.84) | 0.91 |
| CPUs used | 0.29 (0.29–0.32) | 0.44 (0.44–0.46) | 0.65 |
| CPUs used by Redis | 0.00 | 0.00 | 0.90 |
| **One channel with 1,000 subscribers, 2,500 messages per second** | | | |
| Latency, median | 1.07 ms (1.06–1.12) | 2.73 ms (2.64–2.78) | 0.39 |
| Latency, 99th percentile | 2.35 ms (2.16–2.44) | 7.58 ms (6.85–30.70) | 0.31 |
| Latency, 99.9th percentile | 3.02 ms (2.36–7.88) | 12.18 ms (9.71–44.41) | 0.25 |
| CPUs used | 0.84 (0.83–0.86) | 1.98 | 0.43 |
| CPUs used by Redis | 0.04 (0.04–0.05) | 0.04 | 1.21 |
| **1,000 channels with 10 subscribers each, 4,000 messages per second** | | | |
| Latency, median | 72 µs | 71 µs (70–72) | 1.01 |
| Latency, 99th percentile | 127 µs (110–179) | 151 µs (138–206) | 0.84 |
| Latency, 99.9th percentile | 513 µs (303–1,240) | 1.37 ms (1.16–2.37) | 0.37 |
| CPUs used | 0.28 (0.27–0.28) | 0.34 (0.34–0.35) | 0.80 |
| CPUs used by Redis | 0.08 (0.07–0.08) | 0.07 | 1.05 |
| **1,000 channels with 10 subscribers each, 20,000 messages per second** | | | |
| Latency, median | 86 µs (86–88) | 175 µs (174–179) | 0.49 |
| Latency, 99th percentile | 564 µs (157–1,624) | 3.48 ms (2.59–4.76) | 0.16 |
| Latency, 99.9th percentile | 4.91 ms (1.33–24.29) | 10.62 ms (5.82–14.92) | 0.46 |
| CPUs used | 1.16 (1.15–1.18) | 1.17 (1.17–1.20) | 0.99 |
| CPUs used by Redis | 0.35 (0.34–0.35) | 0.15 (0.14–0.15) | 2.37 |
| **100 channels with 10 subscribers each, who publish the messages, 4,000 messages per second** | | | |
| Latency, median | 69 µs (69–71) | 64 µs (63–64) | 1.08 |
| Latency, 99th percentile | 101 µs (95–141) | 111 µs (101–183) | 0.91 |
| Latency, 99.9th percentile | 630 µs (302–5,947) | 457 µs (387–1,796) | 1.38 |
| CPUs used | 0.22 (0.22–0.24) | 0.25 (0.24–0.26) | 0.89 |
| CPUs used by Redis | 0.07 (0.07–0.08) | 0.07 | 1.02 |
| **100 channels with 10 subscribers each, who publish the messages, 60,000 messages per second** | | | |
| Latency, median | 1.07 ms (1.05–1.13) | 1.75 ms (1.70–1.81) | 0.61 |
| Latency, 99th percentile | 2.95 ms (2.87–3.07) | 10.10 ms (8.03–20.91) | 0.29 |
| Latency, 99.9th percentile | 8.72 ms (5.05–14.93) | 26.51 ms (10.95–34.27) | 0.33 |
| CPUs used | 1.57 (1.56–1.57) | 1.74 (1.74–1.75) | 0.90 |
| CPUs used by Redis | 0.42 (0.41–0.42) | 0.11 | 3.77 |

### Reconnect storm with two nodes

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **1,000 channels with 10 subscribers each, 1,000 messages per second, and all clients come back after 5 seconds** | | | |
| Time until a client is back, median | 151.81 ms (144.90–152.70) | 234.37 ms (220.54–240.38) | 0.65 |
| Time until a client is back, 99th percentile | 219.52 ms (216.70–222.08) | 400.38 ms (386.81–431.87) | 0.55 |
| Time until the last is back | 220.29 ms (217.34–222.97) | 401.15 ms (387.84–432.64) | 0.55 |
| CPU time for each client | 26 µs | 50 µs (48–53) | 0.52 |
| Highest memory of the process | 49.9 MiB (48.9–51.1) | 430.2 MiB (420.2–444.5) | 0.12 |
| CPU time of Redis for each client | 14 µs | 12 µs (12–13) | 1.18 |

### Presence with two nodes

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **200 channels with 20 subscribers each, 4,000 of them come or go per second, and the server API is asked 2,000 times** | | | |
| Latency of a change, median | 50 µs (43–52) | 59 µs (58–59) | 0.85 |
| Latency of a change, 99th percentile | 101 µs (98–141) | 320 µs (319–321) | 0.32 |
| Latency of `presence`, median | 79 µs (77–81) | 66 µs (65–69) | 1.20 |
| Latency of `presence`, 99th percentile | 137 µs (118–202) | 319 µs (318–322) | 0.43 |
| Latency of `presence_stats`, median | 67 µs (66–68) | 102 µs (99–141) | 0.66 |
| Latency of `presence_stats`, 99th percentile | 110 µs (104–163) | 346 µs (343–353) | 0.32 |
| CPUs used | 0.14 (0.13–0.15) | 0.17 (0.16–0.17) | 0.83 |
| CPUs used by Redis | 0.08 (0.08–0.09) | 0.07 | 1.20 |

### Activity with two nodes

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **1,000 channels with 20 subscribers each, 5 of them active, 1,000 steps per second** | | | |
| Messages to a client per second | 0.55 | 1.05 | 0.52 |
| Bytes to a client per second | 94 | 157 | 0.60 |
| Time until others know that it began, median | 126.59 ms (125.89–127.04) | 90 µs (89–92) | 1,406.6 |
| Time until others know that it began, 99th percentile | 151.42 ms (150.91–151.68) | 185 µs (163–215) | 818.5 |
| CPUs used | 0.06 (0.06–0.07) | 0.14 (0.14–0.15) | 0.44 |
| CPUs used by Redis | 0.01 | 0.02 | 0.72 |

## Protobuf

The tables above are about JSON. Clients can choose Protobuf instead, whose messages are smaller.

### Highest rate with Protobuf

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers, at the highest rate** | | | |
| Messages per second | 57,327 (54,660–57,327) \* | 2,872 | 20.0 |
| Deliveries per CPU second | 29.2 million (27.8–29.5) \* | 1.44 million (1.43–1.44) | 20.3 |
| Latency at this rate, median | 1.34 ms (1.33–1.39) \* | 24.64 ms (13.62–35.30) | 0.05 |
| Latency at this rate, 99th percentile | 2.81 ms (2.59–8.01) \* | 79.17 ms (47.94–87.36) | 0.04 |
| **1,000 channels with 10 subscribers each, at the highest rate** | | | |
| Messages per second | 91,102 | 40,000 | 2.28 |
| Deliveries per CPU second | 458,719 (456,401–461,330) | 208,916 (206,939–209,774) | 2.20 |
| Latency at this rate, median | 10.35 ms (7.03–12.10) | 3.08 ms (2.57–3.69) | 3.37 |
| Latency at this rate, 99th percentile | 33.34 ms (14.31–73.66) | 33.05 ms (28.32–35.94) | 1.01 |
| **100 channels with 10 subscribers each, who publish the messages, at the highest rate** | | | |
| Messages per second | 536,257 (536,257–562,430) | 255,648 (243,752–268,128) | 2.10 |
| Deliveries per CPU second | 2.89 million (2.88–3.03) | 1.29 million (1.24–1.36) | 2.24 |
| Latency at this rate, median | 11.72 ms (10.41–14.28) | 21.33 ms (16.36–24.43) | 0.55 |
| Latency at this rate, 99th percentile | 29.45 ms (27.02–60.90) | 79.23 ms (62.17–99.71) | 0.37 |

\* The load generator was busy too, so the server may do better.

### Same load with Protobuf

| | sous-realtime | Centrifugo | Ratio |
| --- | --- | --- | --- |
| **One channel with 1,000 subscribers, 200 messages per second** | | | |
| Latency, median | 461 µs (446–504) | 685 µs (677–702) | 0.67 |
| Latency, 99th percentile | 814 µs (798–1,160) | 1.64 ms (1.47–2.21) | 0.50 |
| Latency, 99.9th percentile | 1.33 ms (1.26–5.14) | 2.31 ms (2.11–4.18) | 0.58 |
| CPUs used | 0.29 (0.29–0.30) | 0.47 (0.47–0.50) | 0.61 |
| **One channel with 1,000 subscribers, 1,500 messages per second** | | | |
| Latency, median | 958 µs (948–988) | 3.64 ms (3.59–4.13) | 0.26 |
| Latency, 99th percentile | 2.40 ms (2.30–2.48) | 13.37 ms (13.00–61.70) | 0.18 |
| Latency, 99.9th percentile | 2.57 ms (2.46–5.64) | 18.08 ms (16.88–100.86) | 0.14 |
| CPUs used | 0.75 (0.74–0.76) | 1.97 (1.96–1.98) | 0.38 |
| **1,000 channels with 10 subscribers each, 4,000 messages per second** | | | |
| Latency, median | 34 µs (33–35) | 44 µs (43–44) | 0.77 |
| Latency, 99th percentile | 84 µs (50–96) | 75 µs (73–77) | 1.12 |
| Latency, 99.9th percentile | 267 µs (116–5,171) | 443 µs (261–661) | 0.60 |
| CPUs used | 0.18 (0.17–0.19) | 0.30 (0.29–0.30) | 0.58 |
| **1,000 channels with 10 subscribers each, 20,000 messages per second** | | | |
| Latency, median | 36 µs (35–36) | 43 µs (42–43) | 0.84 |
| Latency, 99th percentile | 61 µs (55–121) | 341 µs (202–34,879) | 0.18 |
| Latency, 99.9th percentile | 938 µs (148–16,063) | 2.56 ms (1.83–69.06) | 0.37 |
| CPUs used | 0.79 (0.78–0.84) | 1.24 (1.22–1.25) | 0.64 |
| **100 channels with 10 subscribers each, who publish the messages, 4,000 messages per second** | | | |
| Latency, median | 31 µs (30–32) | 34 µs (34–35) | 0.91 |
| Latency, 99th percentile | 51 µs (47–79) | 52 µs (50–84) | 0.98 |
| Latency, 99.9th percentile | 420 µs (115–2,301) | 173 µs (142–359) | 2.43 |
| CPUs used | 0.13 (0.12–0.14) | 0.19 (0.19–0.21) | 0.66 |
| **100 channels with 10 subscribers each, who publish the messages, 140,000 messages per second** | | | |
| Latency, median | 1.39 ms (1.36–1.44) | 9.34 ms (9.10–9.42) | 0.15 |
| Latency, 99th percentile | 3.35 ms (3.33–4.05) | 29.86 ms (28.11–31.30) | 0.11 |
| Latency, 99.9th percentile | 5.63 ms (5.01–9.34) | 43.10 ms (42.88–46.75) | 0.13 |
| CPUs used | 1.50 (1.50–1.53) | 1.88 (1.87–1.89) | 0.80 |

At a light load with small channels, sous-realtime is not always ahead for the slowest messages, but the ranges are wide.

## How it was measured

The [load generator and the comparison](https://github.com/cookieMonsterDev/kitchen/tree/master/apps/sous-realtime/benches) are in the repository. They need only Docker and Rust:

```sh
cargo bench -p sous-realtime --bench compare -- --complete
```

This takes about two and a half hours. The directory that it prints gets the raw results of each run as JSON, and the tables of this page. If it was stopped, the same command with `--output <directory>` measures only what is missing. With `--quick` it only shows that everything works.

- **Machine:** an Apple M5 with 10 cores, of which four are fast, and 32 GB of memory. Docker Desktop runs Linux in a virtual machine with 6 CPUs.
- **Centrifugo:** the free version, 6.10.6, the latest stable release in December 2026, with its default settings for messages. Centrifugo PRO was not measured, so nothing here is about it. For idle connections and a reconnect storm, it uses the write buffer pool and read buffers of 512 bytes, which save memory according to its documentation. Before the memory of idle connections is read, it collects its garbage. For presence with Redis, each entry expires on its own, which its documentation offers from Redis 7.4 on. Its license, Apache 2.0, allows publishing results.
- **sous-realtime** has its default settings too, except that a client may send more commands per second. Centrifugo does not limit them by default.
- **Both servers** get 2 CPUs and 4 GB of memory, the same protocol and the same messages with 128 bytes of data, in JSON where a table does not say Protobuf. They run one after another in alternating order, each time in a new container.
- **Two nodes** share these CPUs and this memory evenly. Redis 8.12 has a CPU of its own, and starts empty for each run. Together with the load generator, five CPUs are then busy on four fast cores, which slows both servers. Messages are published on the first node, and half of the subscribers of each channel are on the second.
- **The load generator** has 2 CPUs of its own. With a third one, the server would have to share the fast cores with it. The generator never sleeps while there are messages, because the server would otherwise pay for waking it. It reports how busy it is, and the tables say where it was the limit.
- **Latency** counts from the time when a message should have been sent until a subscriber has it. A server that falls behind cannot hide it by slowing down the generator.
- **The latency of new connections** is different. 64 of them are always in progress, and the next one starts when another has ended. It counts from the start of each one until it has subscribed, so a slower server also gets fewer connections. In a reconnect storm, the time until a client is back counts from the moment when the clients may connect again. At most 4,000 of them connect at the same time, and the others wait for their turn.
- **Each server runs 5 times in each scenario.** Of the 5.9 billion deliveries in these runs, none was lost and none arrived twice. The search for the highest rate also tries rates that are too high. There, both servers lose messages or deliver them late.

### How activity is compared

With Centrifugo, clients publish small messages to a second channel. Each step of a client is one of these: it begins, renews or ends its activity. Both servers get the same steps with 43 bytes of data, but they do not do the same with them:

| | sous-realtime | Centrifugo |
| --- | --- | --- |
| Subscribers get | Only who began and who ended | Every message, also each renewal |
| When | Changes are combined for at least 100 ms, so they show later | At once |
| A client vanishes | The server ends its activity | Each receiver needs timers of its own to notice |
| Somebody subscribes later | They get what is going on | They learn nothing until the next renewal |

What the timers cost the receivers is not measured.

### What the numbers do not show

- **Clients are on the same machine.** The CPU time of a write includes the work of receiving it, which clients on other machines would do themselves. Both servers pay it.
- **Only small messages were measured.**
- **Half of the changes to a presence wait for Redis.** With several nodes, sous-realtime answers `subscribe` when Redis knows of the client, but `unsubscribe` without waiting. The latency of a change mixes both, so to subscribe takes longer than its median says.
- **It is a laptop.** The system can pause the virtual machine for some milliseconds, which shows in the highest latencies of both servers. Somebody used it during 13 of the 35 scenarios, so these were measured again, for both. In the first try, the highest rates of both were lower, and so was the advantage: 15 instead of 20 times in the large channel, 1.8 instead of 2.3 times with 1,000 channels, and 1.9 instead of 2.1 times with publishers.
