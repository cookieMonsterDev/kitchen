---
title: Performance
description: How many messages one node sends, how fast and with how much CPU time and memory, a comparison with Gorush, and which targets were missed.
order: 4
---

One node with 2 CPUs sends 10,000 messages per second without losing one, and needs 6 to 59 MB of memory for it. Its highest rate is 32,000 to 59,000 per second, depending on the database and the form of the requests. For the same CPU time it sends 1.3 to 2.7 times as many messages as Gorush. The target there was 2 times, and [most cases miss it](#compared-with-gorush).

All providers were simulated. These numbers say what sous-push can do, and not what Apple, Google or a browser's push service accept from you.

## The targets

| Target | Result |
| --- | --- |
| 10,000 messages per second on one node with 2 CPUs | **Reached** in all 12 cases, and none was lost |
| Less than 150 MB of memory | **Reached.** The most in any run was 87 MB with SQLite and 77 MB with PostgreSQL. The PostgreSQL server itself needed up to 41 MB more |
| 99% of the urgent messages wait for less than a second while many others are sent | **Reached** with 16 ms on SQLite and 12 ms on PostgreSQL, next to normal messages to 500 users each |
| 2 times as many messages as Gorush for the same CPU time | **Missed** in 5 of 8 cases, reached in 3 |
| A campaign to 1 million devices in less than 2 minutes | Not measured. sous-push has no campaigns yet |

In all tables, a number is the median of 5 runs, with the lowest and the highest one in brackets. There are no brackets when all runs had the same. A message to 500 users counts as 500, because it goes to 500 devices.

## Compared with Gorush

[Gorush](https://github.com/appleboy/gorush) is an open source server that also sends to Apple and Firebase. The two do not do the same work:

- **Gorush stores neither devices nor messages.** It gets the tokens of the devices in each request, and loses what waits when it stops.
- **sous-push gets users, and finds their devices** among a million. It stores each message before it answers, and the result of each delivery.
- **The CPU time of PostgreSQL counts for sous-push** in all numbers.

### Messages for the same CPU time

Each server has the API and the number of connections that suit it best. For Gorush, that is always gRPC, and for single messages 64 connections. sous-push has 512. The numbers are the CPU time for each message, and how many times as many messages sous-push sends with it.

| | Gorush | sous-push, SQLite | sous-push, PostgreSQL |
| --- | --- | --- | --- |
| Apple, 500 users in a request | 30.4 µs (29.5–33.1) | 11.4 µs (11.1–13.2), **2.66 times** | 14.6 µs (13.9–18.4), **2.07 times** |
| Firebase, 500 users in a request | 39.8 µs (39.3–43.5) | 21.1 µs (20.8–22.6), **1.89 times** | 23.7 µs (22.6–25.8), **1.68 times** |
| Apple, one user in a request | 59.7 µs (58.8–72.4) | 38.7 µs (35.7–46.0), **1.54 times** | 47.4 µs (46.1–53.0), **1.26 times** |
| Firebase, one user in a request | 94.3 µs (90.4–103.9) | 40.8 µs (40.4–50.0), **2.31 times** | 55.2 µs (49.1–74.8), **1.71 times** |

So the target of 2 is reached for 500 users with Apple on both databases, and for one user with Firebase on SQLite. It is missed in the other five cases.

**With 64 connections for both, single messages always miss it.** sous-push then needs more CPU time with SQLite, probably because fewer messages share a transaction:

| | Gorush | sous-push, SQLite | sous-push, PostgreSQL |
| --- | --- | --- | --- |
| Apple, one user in a request | 59.7 µs (58.8–72.4) | 59.6 µs (57.6–62.3), **1.00 times** | 49.9 µs (48.0–64.5), **1.20 times** |
| Firebase, one user in a request | 94.3 µs (90.4–103.9) | 62.9 µs (60.8–66.2), **1.50 times** | 54.4 µs (50.5–56.2), **1.73 times** |

### As fast as possible

The load generator sends as fast as the server accepts, with at most 16,000 messages on their way. PostgreSQL has a CPU of its own here, besides the two of the server.

**Messages per second:**

| | sous-push, SQLite | sous-push, PostgreSQL | Gorush, HTTP | Gorush, gRPC |
| --- | --- | --- | --- | --- |
| Apple, 500 users in a request | 49,803 (49,303–49,990) | 49,299 (47,465–49,517) | 40,555 (39,488–41,731) | 63,706 (58,467–65,166) |
| Firebase, 500 users in a request | 27,755 (27,622–27,810) | 27,731 (27,653–27,755) | 42,975 (42,376–43,803) | 44,661 (41,294–44,690) |
| Apple, one user in a request | 29,997 (26,407–32,863) | 42,175 (38,150–43,612) | 23,154 (21,180–23,594) | 30,553 (27,422–31,750) |
| Firebase, one user in a request | 26,932 (25,404–27,003) | 26,778 (24,822–26,979) | 15,749 (15,488–16,765) | 19,565 (17,477–20,259) |
| Apple, one user, 64 connections | 9,307 (9,189–9,498) | 38,409 (29,582–39,661) | 24,180 (21,525–24,662) | 31,508 (26,132–32,064) |
| Firebase, one user, 64 connections | 9,410 (9,221–9,505) | 27,184 (26,911–27,309) | 16,918 (14,741–17,043) | 20,595 (18,753–21,489) |

**Time until the provider has a message, median and 99th percentile:**

| | sous-push, SQLite | sous-push, PostgreSQL | Gorush, HTTP | Gorush, gRPC |
| --- | --- | --- | --- | --- |
| Apple, 500 users in a request | 249 and 276 ms | 251 and 300 ms | 317 and 394 ms | 178 and 364 ms |
| Firebase, 500 users in a request | 501 and 520 ms | 501 and 520 ms | 286 and 599 ms | 273 and 568 ms |
| Apple, one user in a request | 22 and 34 ms | 29 and 75 ms | 34 and 137 ms | 9.6 and 34 ms |
| Firebase, one user in a request | 357 and 516 ms | 506 and 520 ms | 109 and 353 ms | 19 and 131 ms |
| Apple, one user, 64 connections | 7.4 and 16 ms | 2.2 and 5.3 ms | 2.9 and 26 ms | 1.0 and 10 ms |
| Firebase, one user, 64 connections | 7.4 and 15 ms | 483 and 510 ms | 1.4 and 55 ms | 1.7 and 16 ms |

**Highest memory, without cached files and without PostgreSQL:**

| | sous-push, SQLite | sous-push, PostgreSQL | Gorush, HTTP | Gorush, gRPC |
| --- | --- | --- | --- | --- |
| Apple, 500 users in a request | 38 MB (38–40) | 19 MB (18–20) | 139 MB (139–146) | 180 MB (179–180) |
| Firebase, 500 users in a request | 39 MB (39–40) | 20 MB (19–20) | 221 MB (219–226) | 237 MB (227–299) |
| Apple, one user in a request | 75 MB (72–77) | 60 MB (59–65) | 228 MB (215–250) | 184 MB (178–198) |
| Firebase, one user in a request | 83 MB (78–85) | 62 MB (60–63) | 324 MB (321–721) | 251 MB (193–260) |
| Apple, one user, 64 connections | 30 MB (29–31) | 37 MB (29–40) | 135 MB (131–139) | 133 MB (132–137) |
| Firebase, one user, 64 connections | 44 MB (42–44) | 42 MB (42–43) | 179 MB (168–260) | 139 MB (129–149) |

### Where Gorush is faster

- **500 users in a request.** Gorush reaches a higher rate with Firebase, about 43,000 to 45,000 per second instead of 28,000, and through gRPC also with Apple, 64,000 instead of 50,000. sous-push used 18 to 27% of its two CPUs there, so something else limits it. With Firebase, this is probably the number of connections: 16 by default, with 100 requests at the same time on each and an answer after 50 ms, can carry 32,000 per second at most. More of them with [`max_connections`](../configuration/#firebase) were not measured. For Apple, the cause is not known.
- **Few connections and SQLite.** With 64 connections that each wait for their answer, single messages reach only about 9,300 per second. An answer takes 6 ms, because sous-push first stores the message. More connections, [several messages in a request](../api/#send-several-messages) or PostgreSQL help.
- **The time of a single message.** Through gRPC, the median until the provider has it is lower with Gorush in every case. It has nothing to store and no device to look up.

## 10,000 messages per second

Requests start at a fixed rate for 20 seconds, also when earlier ones have no answer yet. The times count from the moment when a request should have started until the provider has the message.

| | Database | Median | 99th percentile | CPU time of a message | Highest memory |
| --- | --- | --- | --- | --- | --- |
| Apple, one message in a request | SQLite | 7.0 ms (6.3–7.2) | 16 ms (15–30) | 61.2 µs (57.4–71.0) | 50 MB (47–53) |
| | PostgreSQL | 2.0 ms (2.0–2.1) | 13 ms (9.6–28) | 85.4 µs (83.8–93.9) | 26 MB (25–29) |
| Firebase, one message in a request | SQLite | 7.4 ms (7.1–8.9) | 58 ms (18–74) | 61.0 µs (52.7–71.6) | 57 MB (56–60) |
| | PostgreSQL | 2.2 ms (2.1–2.3) | 23 ms (18–239) | 88.0 µs (87.2–94.1) | 36 MB (33–38) |
| Apple, one message to 500 users | SQLite | 14.5 ms (14.1–14.7) | 26 ms (21–26) | 27.5 µs (27.2–34.3) | 26 MB (26–27) |
| | PostgreSQL | 10.1 ms (9.8–10.7) | 21 ms (19–23) | 24.4 µs (24.2–31.9) | 6 MB |
| Firebase, one message to 500 users | SQLite | 13.9 ms (13.6–14.8) | 24 ms (23–27) | 41.3 µs (38.8–42.7) | 32 MB (31–32) |
| | PostgreSQL | 9.7 ms (9.5–10.5) | 18 ms (14–35) | 32.8 µs (32.5–35.1) | 10 MB (10–11) |
| Apple, 100 messages in a request | SQLite | 6.9 ms (6.3–7.2) | 16 ms (15–36) | 35.2 µs (33.1–40.0) | 58 MB (57–60) |
| | PostgreSQL | 4.8 ms (4.3–5.1) | 14 ms (11–55) | 41.6 µs (37.0–48.0) | 37 MB (36–38) |
| Firebase, 100 messages in a request | SQLite | 7.1 ms (6.9–7.4) | 17 ms (15–19) | 41.1 µs (40.1–41.8) | 59 MB (59–60) |
| | PostgreSQL | 4.5 ms (4.0–4.9) | 15 ms (8.8–23) | 44.5 µs (41.4–49.4) | 38 MB (38–39) |

With PostgreSQL, 12 to 36 µs of the CPU time are in the database. The generator counted 9,957 to 9,979 messages per second, because it also counts the time until the last ones have arrived.

## The highest rate

A rate counts when nothing is lost and 99% of the messages reach the provider within 500 ms. The search stops when two rates are at most 5% apart. All messages go to Apple.

| | Database | Messages per second | Median | 99th percentile | Highest memory |
| --- | --- | --- | --- | --- | --- |
| One message in a request | SQLite | 32,208 (28,284–32,208) | 13 ms (12–14) | 52 ms (38–175) | 73 MB (70–77) |
| | PostgreSQL | 41,770 (40,000–47,568) | 17 ms (5.3–65) | 88 ms (47–123) | 59 MB (58–67) |
| One message to 500 users | SQLite | 49,673 | 10 ms (9.6–13) | 22 ms (15–27) | 33 MB |
| | PostgreSQL | 49,673 | 9.5 ms (5.6–18) | 39 ms (37–70) | 12 MB (11–12) |
| 100 messages in a request | SQLite | 45,551 (43,620–47,568) | 14 ms (14–17) | 25 ms (23–69) | 84 MB (80–87) |
| | PostgreSQL | 59,072 (56,568–59,072) | 39 ms (20–105) | 80 ms (68–179) | 73 MB (73–77) |

The server used 18 to 59% of its two CPUs at these rates.

## Urgent messages

Normal messages to 500 users each are sent as fast as possible, about 50,000 per second, with up to 100,000 on their way. So each one waits for about 2 seconds. Meanwhile, 20 urgent messages per second go to one user each:

| | Median | 99th percentile | Longest |
| --- | --- | --- | --- |
| SQLite | 4.9 ms (4.0–5.1) | 16 ms (10–18) | 54 ms (42–62) |
| PostgreSQL | 2.7 ms (2.1–2.9) | 12 ms (6.5–29) | 73 ms (29–84) |

Each run had about 490 urgent messages.

## How it was measured

The [load generator, the comparison](https://github.com/cookieMonsterDev/kitchen/tree/master/apps/sous-push/benches) and the [simulated providers](https://github.com/cookieMonsterDev/kitchen/tree/master/apps/sous-push/simulator) are in the repository. They need only Docker with 6 CPUs and Rust. This command, in the root of the repository, has measured everything on this page in two hours:

```sh
cargo bench -p sous-push --bench compare -- --shorten 3 --scenarios \
single,single-fcm,many,many-fcm,batch,batch-fcm,urgent,\
gorush-apns-many,gorush-fcm-many,gorush-apns-single,gorush-fcm-single,\
gorush-apns-single-64,gorush-fcm-single-64,single-limit,many-limit,batch-limit
```

The directory that it prints gets the raw results of each run as JSON, and all metrics as tables. With `--quick` it only shows that everything works.

- **Machine:** an Apple M5 with 10 cores, of which four are fast, and 32 GB of memory, with macOS 27.3. Docker Desktop 29.10.2 runs Linux 7.0 in a virtual machine with 6 CPUs and 10 GB.
- **CPUs:** the server has two, and 2 GB of memory. The simulated providers and the load generator have two each. With PostgreSQL, the database gets one of its own, and one less is left for the generator. The providers and the generator were never the limit: they used at most 42% of their CPUs.
- **sous-push:** the commit [`f581a3d`](https://github.com/cookieMonsterDev/kitchen/commit/f581a3db5fbd46601bdd01228a20decf6afbe421), before its first release, with its default settings, except that it logs only errors and has no quota for Firebase. PostgreSQL is 18.7 with its default settings.
- **Gorush:** version 1.23.0, the image `appleboy/gorush:1.23.0@sha256:8f6ef6e84e24d8bd391acefc87dfb59456fd5cb8edf6257d6279917948a85504`. It has [settings](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/benches/compare/servers.rs) that let it send much faster than its default ones. For example, it may have 4,000 requests to Apple at the same time.
- **Simulated providers:** they answer after 20 to 80 ms, without errors and quotas. Apple takes 1,000 requests at the same time on a connection, and Firebase 100. Both servers reach them over TLS.
- **Devices:** 1 million are registered, one for each user.
- **Runs:** each server has 5 in each case, in new containers. The servers take turns, and the order changes from run to run. The runs were short, because they had only a third of the usual messages: 20 seconds at 10,000 per second, 27 with urgent messages, 5 at each rate of the search, and 2 to 12 seconds for the comparison with Gorush, which has 100,000 or 333,000 messages in each.
- **Lost and repeated messages:** none, in 42.9 million of sous-push and 10.7 million of Gorush. At the rates that the search found too high, sous-push was late or answered `503`, and lost nothing either.

### What the numbers do not show

- **It is a laptop, and somebody used it.** In seven of the 220 runs, other programs needed more than two CPUs for some time, or another container ran. They were not repeated. Without them, the medians of the CPU time change by at most 0.3 µs. In 29 more, other programs needed more than one CPU. Without those too, the medians change by at most 2.9 µs. Only one of all these runs is from the comparison with Gorush. The check looked every ten seconds, so it can have missed something in short runs.
- **There is no network.** Everything runs on one machine. A real network, a real provider and a PostgreSQL server that is farther away add their own times.

These were not measured:

- Campaigns, because sous-push has none yet
- Web Push, whose messages are encrypted for each browser
- Providers that fail or ask to slow down
- The memory of a node that has nothing to do
- Deleting users while messages are sent
- What optional features cost, such as an `Idempotency-Key`, webhooks or telemetry
- Several nodes
