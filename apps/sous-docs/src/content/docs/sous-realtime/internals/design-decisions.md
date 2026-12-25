---
title: Design decisions
description: Choices that are not obvious from the code of sous-realtime, with the reason for each.
order: 1
---

Choices that are not obvious from the code, with the reason for each.

## Protocol

**It is an implementation of its own.** It follows the public documentation of Centrifugo and the [schema of its client protocol](https://github.com/centrifugal/protocol). No source code of Centrifugo was copied or translated.

**The messages are written by hand as Rust types, not generated.** One type has the names for JSON and the numbers for Protobuf, so both encodings share it. The build needs no Protobuf compiler.

**Only the subprotocol chooses the encoding.** A client that asks for `centrifuge-protobuf` gets Protobuf, and every other gets JSON. The official SDKs do this.

**Payloads are passed on unread.** The `data` of a message is only checked to be valid JSON, and is otherwise just bytes.

**What a client publishes must be JSON, unless the namespace says otherwise.** In Centrifugo it is the other way round. A client with JSON that has to get anything else is disconnected with a code that tells it not to come back, so one client could do that to all others in a channel. The option `publication_data_format` is that of Centrifugo.

## Connections

**A node is divided into shards.** Each has a thread, a listener and a part of the connections. A connection stays on its shard, so its state needs no locks and no atomic counters. Linux spreads new connections over the listeners, and a shard that has clearly more connections than another hands new ones over, because the fullest shard decides how late the last subscriber of a large channel gets a message. The price is that a shard with unusually busy connections cannot give work to another.

**Each shard stays on its own CPU** if there are as many shards as CPUs. Linux likes to move a thread to the CPU of the one that wakes it, and shards wake each other all the time. One then waited while another CPU had nothing to do. This makes latency steadier, but saves no CPU time: in five runs with many small channels under heavy load, the 99th percentile was between 50 µs and 62 µs with it, and between 51 µs and 7.9 ms without it.

**An HTTP library handles the handshake, and nothing after it.** Clients and the server API share a port, and a reverse proxy may use one connection for both. After the handshake, the shard takes the connection and the buffers of the library are gone. Reading the request by hand instead saved only 3% of the CPU time of a new connection.

**A new connection has to show soon what it is for.** Each shard keeps at most 1,024 connections that have neither become a WebSocket nor brought a request with an API key. When there are more, it drops the one that has taken longest. Otherwise somebody who opens connections and does nothing useful with them could keep everybody else out.

**WebSocket has a small implementation of its own.** Libraries keep a buffer for each connection, and encode a message again for each client.

**An idle connection holds no buffers.** All connections of a shard read into the same buffer, and only the start of an incomplete message is copied for later. What waits to be sent is a list of shared messages.

**Nothing is read from a client that does not read.** Its commands and pings would only cause more replies, which would have to wait in memory. The server then does not see the answer to its own ping either, so it goes on as if the client had answered, as long as the client takes data. It treats clients that it has not read because the node was congested in the same way. Before `connect`, only congestion counts: a client that does not read gets no more time for it.

**A client that sends without a pause gets one turn, then all others.** A turn is at most 64 KiB. After it, the shard first looks for connections that have become ready in the meantime. Otherwise the runtime would look only once in 61 turns, and others would wait for all of them.

**One timer wheel per shard replaces timers per connection.** Each connection waits for one thing at a time: `connect`, the next ping, or the answer to the last one. The wheel turns every 250 ms, which is exact enough for all of them.

**Pings come from the server, as the protocol wants it.** A client answers with an empty command. One that does not answer [in time](../../reference/configuration/) is disconnected with a code that lets it come back.

**Closing takes up to 5 seconds**, also during a shutdown. The server first sends the reason and then waits for the client to close its side. If it closed at once while data from the client was unread, the system would reset the connection, and the client could lose the reason.

**WebSocket compression is not supported.** Each connection would need its own memory for it, and each message its own work for every subscriber.

## Delivery

**A message is encoded once for each encoding.** All subscribers send the same bytes, including the WebSocket header.

**A lock covers one 256th of the channels.** It orders the messages of a channel and hands each to the shards that have subscribers. Everything after it happens on the shards.

**Waiting messages are combined into one write.** A shard first takes the messages that have arrived, up to 256, and then writes to 64 connections at a time. What arrives meanwhile joins the output of those that still wait. Copying small messages together costs far less than another call into the system.

**A busy client is written to every two milliseconds on average.** Up to four writes in a row go out at once, because a client often gets a few messages together, such as a reply and the publication that it caused. After that, messages wait and share a write. Without the four, every such pair waited for a timer, and new connections cost twice the CPU time. Messages that come at least two milliseconds apart are never delayed.

**Whoever brings messages waits when a shard cannot keep up.** At most about 4 MiB wait for a shard. Above that, the node reads nothing further from its clients and answers no further publish requests until half of it is gone. Without this limit, clients that published 512,000 messages per second filled 4 GB of memory within seconds. With it, the node needed about 12 MB and delivered all of them. A request to the server API waits only once, so that clients who publish without a pause cannot keep the backend out.

**A client that is too slow is disconnected at 1 MiB.** What waits for it is dropped, and it gets a code that lets it come back. The server writes to it once more before it gives up, and only counts what waited before the new message. So a large message does not disconnect a client by itself, but the next one does if more than 1 MiB still waits then. Pings do not count as messages here.

## Security

**API keys are stored as SHA-256.** The configuration holds no key that works. They are long random values, so a slow hash would add only load.

**Problems of the configuration never quote a value**, because it can be a secret. They name the setting, the line and what was expected there, and only the names of namespaces and keys.
