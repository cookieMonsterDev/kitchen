---
title: Design decisions
description: Choices that are not obvious from the code of sous-realtime, with the reason for each.
order: 1
---

Choices that are not obvious from the code, with the reason for each.

## Protocol

**It is an implementation of its own.** It follows the public documentation of Centrifugo and the [schema of its client protocol](https://github.com/centrifugal/protocol). No source code of Centrifugo was copied or translated.

**The messages are written by hand as Rust types, not generated.** One type has the names for JSON and the numbers for Protobuf, so both encodings share it. The build needs no Protobuf compiler.

**Compatibility ends at the client protocol and the server API.** The official SDKs need both, and nobody has to write new ones. Settings, defaults and everything else are what fits this server best. Where the documentation of the protocol leaves something open, such as a second `connect`, a container with Centrifugo was asked, because the SDKs expect what it does. [Compatibility](../../reference/compatibility/) lists the differences.

**Features that few apps need are missing**, such as delta compression and map subscriptions. Each would make the path of every message longer or the code harder to change.

**Only the subprotocol chooses the encoding.** A client that asks for `centrifuge-protobuf` gets Protobuf, and every other gets JSON. The official SDKs do this.

**Payloads are passed on unread.** The `data` of a message is only checked to be valid JSON, and is otherwise just bytes.

**What a client publishes must be JSON, unless the namespace says otherwise.** A client with JSON that has to get anything else is disconnected with a code that tells it not to come back, so one client could do that to all others in a channel.

## Settings

**One option for each thing that clients can do.** It names who may do it: nobody, subscribers, users, everyone or the backend. With a switch for each group, some combinations would mean nothing, and an app could be open to more clients than its owner sees at a glance.

**Everything starts closed.** A namespace that forgets an option lets too few in, which somebody notices, and not too many, which nobody does.

**A history brings recovery with it.** Whoever keeps messages wants clients that come back to get them. So this is on with every history, and the client does not have to ask for it. The price is that every subscriber can get the last messages, also those from before it came, because the server cannot check which one a client really had. `recovery = false` prevents that.

**A connection without a user is a normal one.** Not every app has users. What identifies such a client in the presence is the ID of its connection.

**The status `401` or `403` of the backend refuses.** Most web frameworks answer with these when a session is over, without any code for sous-realtime. Any other unusual status counts as a failure, which must not end anything. There is one exception: when something is to be renewed, every redirect and client error refuses, except `404`, `408` and `429`, which can be over soon. The same request would get the same answer again, such as the way to a login page, or an error about a header that the client has chosen. So the client could keep its access for ever. For other questions these are a failure, because a faulty version of the backend would otherwise send clients away for good.

**What the backend allowed for a time starts again after it.** A client without a token has nothing to renew, and SDKs give up for good when they are told to. So such a client is not told. Its connection or subscription ends on time with a code after which SDKs come back, and the backend decides again.

**Impossible combinations stop the start**, such as access to a history that is not kept. Otherwise the option would do nothing, and nobody would know why.

## Connections

**A node is divided into shards.** Each has a thread, a listener and a part of the connections. A connection stays on its shard, so its state needs no locks and no atomic counters. Linux spreads new connections over the listeners, and a shard that has clearly more connections than another hands new ones over, because the fullest shard decides how late the last subscriber of a large channel gets a message. Only clients without WebSocket stay where they came in, because the HTTP server there sends their output. The price is that a shard with unusually busy connections cannot give work to another.

**Each shard stays on its own CPU** if there are as many shards as CPUs. Linux likes to move a thread to the CPU of the one that wakes it, and shards wake each other all the time. One then waited while another CPU had nothing to do. This makes latency steadier, but saves no CPU time: in five runs with many small channels under heavy load, the 99th percentile was between 50 µs and 62 µs with it, and between 51 µs and 7.9 ms without it.

**An HTTP library handles the handshake, and nothing after it.** Clients and the server API share a port, and a reverse proxy may use one connection for both. After the handshake, the shard takes the connection and the buffers of the library are gone. Reading the request by hand instead saved only 3% of the CPU time of a new connection.

**A new connection has to show soon what it is for.** Each shard keeps at most 1,024 connections that have neither become a WebSocket or a stream nor brought a request with an API key. When there are more, it drops the oldest one, and a request from a client without WebSocket makes its connection the newest again. Otherwise somebody who opens connections and does nothing useful with them could keep everybody else out. But each has at least a tenth of a second, and the shard accepts nobody meanwhile, because when many clients come back at once, most of them are clients whose turn has not come yet. Without that time, 10,000 clients that came back needed 1.0 seconds instead of 0.12, and thousands of attempts failed.

**WebSocket has a small implementation of its own.** Libraries keep a buffer for each connection, and encode a message again for each client.

**An idle connection holds no buffers.** All connections of a shard read into the same buffer, and only the start of an incomplete message is copied for later. What waits to be sent is a list of shared messages.

**Nothing is read from a client that does not read.** Its commands and pings would only cause more replies, which would have to wait in memory. The server then does not see the answer to its own ping either, so it goes on as if the client had answered, as long as the client takes data. It treats clients that it has not read because the node was congested in the same way. Before `connect`, only congestion counts: a client that does not read gets no more time for it.

**A client that sends without a pause gets one turn, then all others.** A turn is at most 64 KiB. After it, the shard first looks for connections that have become ready in the meantime. Otherwise the runtime would look only once in 61 turns, and others would wait for all of them.

**A connection does one thing at a time.** Most commands are done at once. One that has to wait, for example for the backend, holds back the later commands of the same client, so that they are done in order. Messages still go out meanwhile, and nobody else waits. What the server does to a connection, such as what the server API asks for or the end of a subscription, waits for its turn in the same way. So nothing changes under a command that waits. Two things do not wait. `disconnect` closes a connection at once. And when the server API unsubscribes a client, it gets no more messages of the channel from that moment on, and nothing more about the activity that it followed or the users that it watched with that subscription. Otherwise the backend could take away the access, publish something secret, and the client would still get it.

**Clients without WebSocket are ordinary connections.** Only the way in and out differs: an HTTP response that stays open takes the output, and each request of the client brings a message. The request names the shard and the place of the connection, so no table of sessions is needed, and a random secret in it keeps others out. When a node stops, these clients are sent away first, because their requests need new connections, which it no longer accepts.

**A stream ends with its HTTP connection.** An HTTP server waits as long as it takes for a client to read a response, and keeps the output for it. So a stream that ended is cut off after 5 seconds, and nobody can use its connection for another one.

**The request for SSE may only connect.** Everything of it is in the URL, and any page can make a browser open that with the cookies of the user. Older browsers do not say which page it was.

**Many clients at once wait for a turn.** By default, at most 256 are let in at the same time, which protects the backend from a storm of questions after an interruption. A turn ends when the client is let in, and does not wait until the other nodes have learned that it has joined a channel. Who has waited for 3 seconds is told to come back later. SDKs do so after a random time that grows with each attempt, so the storm spreads out. Clients that the server has to subscribe again because a history is lost wait in the same line, but as long as it takes, because they are connected already.

**Limits of commands count with one number.** It says when all commands so far would have ended if each took its share of a second. This needs 8 bytes for each connection and no timer. Refused commands count too, so a client that does not slow down is disconnected.

**One timer wheel per shard replaces timers per connection.** Each connection waits for one thing at a time: `connect`, the next ping, or the answer to the last one. A second timer is only there when something of the connection expires. It is never set more than 5 minutes ahead, because the wheel keeps a timer until it is due, even when nobody needs it any more. The wheel turns every 250 ms, which is exact enough for all of them.

**Pings come from the server, as the protocol wants it.** A client answers with an empty command. One that does not answer [in time](../../reference/configuration/) is disconnected with a code that lets it come back. Without WebSocket, answers come in requests of their own and do not show that the client reads, so there the server also ends a connection that has read nothing since the last ping.

**Closing takes up to 5 seconds**, also during a shutdown. The server first sends the reason and then waits for the client to close its side. If it closed at once while data from the client was unread, the system would reset the connection, and the client could lose the reason.

**WebSocket compression is not supported.** Each connection would need its own memory for it, and each message its own work for every subscriber.

## Delivery

**A message is encoded once for each encoding.** All subscribers send the same bytes, including the WebSocket header.

**A lock covers one 256th of the channels.** It orders the messages of a channel and hands each to the shards that have subscribers. Everything after it happens on the shards.

**Waiting messages are combined into one write.** A shard first takes the messages that have arrived, up to 256, and then writes to 64 connections at a time. What arrives meanwhile joins the output of those that still wait. Copying small messages together costs far less than another call into the system.

**A busy client is written to every two milliseconds on average.** Up to four writes in a row go out at once, because a client often gets a few messages together, such as a reply and the publication that it caused. After that, messages wait and share a write. Without the four, every such pair waited for a timer, and new connections cost twice the CPU time. Messages that come at least two milliseconds apart are never delayed.

**Whoever brings messages waits when a shard cannot keep up.** At most about 4 MiB wait for a shard. Above that, the node reads nothing further from its clients and answers no further publish requests until half of it is gone. Without this limit, clients that published 512,000 messages per second filled 4 GB of memory within seconds. With it, the node needed about 12 MB and delivered all of them. A publish request to the server API waits only once, and a broadcast once for up to 8 channels, so that clients who publish without a pause cannot keep the backend out.

**A subscriber knows after which offset it gets messages.** A client that catches up is added to the channel first, and then the history is read. The shard keeps what comes in between until the client knows that it is subscribed, up to 1 MiB for each channel. A message can then be in both, so the history says up to which offset the client is served, and the shard skips every message that is not newer. So the channel is not locked while a client recovers, and no message is missing or there twice. When more than 1 MiB comes in between, the client has to subscribe again.

**The history of a channel is under the same lock as its order.** Offsets, idempotency keys and versions are checked in the order in which messages are passed on.

**An epoch changes only when a history is lost.** Clients whose position belongs to another one are told to subscribe again. They then learn whether they can recover. In channels that the server has chosen, it subscribes them again itself.

**A client that is too slow is disconnected at 1 MiB**, unless the settings say otherwise, and at four times as much without WebSocket, because the HTTP server takes output only from time to time. What waits for it is dropped, and it gets a code that lets it come back. The server writes to it once more before it gives up, and only counts what waited before the new message. So a large message does not disconnect a client by itself, but the next one does if more than 1 MiB still waits then. Pings do not count as messages here. A reply with the history ends with the message before the one that would exceed this limit, but has at least one. A client that needs more asks again, and one that missed more cannot recover.

**Replies do not make a client too slow, because it has asked for them.** When it comes back to many channels at once, it can get much more than 1 MiB. If that counted, it would be disconnected every time it comes back. Instead, its next command waits while more than 64 KiB of replies do. So a client that does not read gets nothing more, and costs no more memory than one reply.

**A client that has missed more than 1 MiB in one channel has to load the state anew.** After it was too slow in a single busy channel, that is always so. A larger reply would not help it: SDKs give up after five seconds, connect again and ask for the same, so a client with a slow connection would never get on.

**Positions of idle channels have a limit.** A client can invent names, and a channel with a history remembers its position for 30 days. The oldest of these are forgotten when there are more than 250,000. That is safe, because the channel then gets a new epoch, and clients learn that they cannot recover.

## Activity and status

**The app names everything.** There is no kind of activity and no status in the code, except `offline`, which only the server can notice. A chat needs other names than a workshop with machines, and some apps have no users at all.

**Clients use what every SDK already has.** They say something with an RPC call, and learn about others through a subscription. So nobody has to write an SDK, or wait for one.

**Activity is a channel beside the channel.** Most subscribers of a large channel need not know who is typing there, and get nothing about it. It also shows clients that know nothing about activity no messages that they cannot read.

**Only the server ends an activity for sure.** Its lifetime runs there, because a client that is gone cannot say so. It also ends with the subscription and the connection, without waiting for the lifetime.

**A message says what has changed, and never everything.** With 50 people typing, the whole list after each change would be long. A client that comes later first gets what the others were told last, together with the number of that message, and then every message with a higher number. So it can neither miss a change nor see one twice.

**Changes wait for a tenth of a second.** Somebody who types causes many changes, which then share one message, and what begins and ends within that time causes none. A person does not notice the delay.

**The names in a message are limited, the count is not.** Otherwise the size of a message would grow with the size of the channel, and the work with its square. The ones who began first are named, so that the list stays as it is while others come.

**One task looks after all lifetimes.** It sleeps until the next one is over. A timer for each activity would cost more than the activity itself, because most are renewed or cleared before.

**A renewal costs no message and no timer.** It only moves the end of the activity, also when another device of the user has said something else since. The task sees that when the earlier end has come, and looks again later.

**Who watches a status names the users.** Without a list, every client would get the changes of all users. The server keeps those who watch by user, in the same way as the subscribers of a channel, so a change goes only to them.

**A short absence is not reported.** A phone that changes the network is gone for a moment, and everybody who watches would see it go and come back. So the status of a connection counts for some seconds after its end, also while the user has other devices.

**Nobody may watch anybody by default.** Whether somebody is there can be private, and the server cannot know who may see it.

**A new connection takes the place of one that has just ended**, with its status. The server cannot tell a reconnect from another device. If every new connection began with the first status, somebody who is away would seem to be back whenever the phone changes the network. When several have ended, it takes the place of the last one. That can be the wrong one, but others only see the combination, which stays the same. If the client then says that it has another status, the server knows whose place it should have had, and the two swap. That is one reason why a client says its status again after it has connected.

**The token of a client that connects cannot show somebody who is hidden.** SDKs use the one that they have, which can be older than the wish to hide. When they renew it, they ask the app for another one, so only then `false` in it counts.

**Hidden looks like offline for others**, with the last active time that the user had at the moment of hiding. An answer such as "hidden", or without a time, would tell for as long as it lasts what the user wanted to hide. Only whoever watches at that moment can notice that the delay before `offline` was missing. To keep a user visible for some seconds after the wish to hide would be worse.

## Several nodes

**Each node's own memory is the truth about its clients.** Redis has a part for each node: who is in a channel there, what they do, and which status they have. Whoever needs the whole puts the parts together. So no failure of Redis can make a node forget something, and afterwards it only writes its part again.

**A node writes what is true now, not everything that has happened.** It keeps a list of what has changed for each kind, such as presence or statuses, and one task for each list writes the current state of it. When Redis is slow, something that changes ten times is written once, and a list cannot grow without a limit. The lists do not wait for each other: after an interruption, a node with many clients writes its presence for longer than everything else.

**After an interruption, a node is a new one for the others.** Nobody knows which of its last commands Redis has carried out. So it takes another ID and writes everything again, and the others remove what the former one has left, like that of a node that has crashed. This is one way for both cases, and not a repair for each kind of failure. The price is that others can see a client twice for a moment.

**A message is stored and sent in one step.** A script gives it an offset, adds it to the history and sends it to the nodes. So all nodes get the messages of a channel in the same order. A node that finds a gap in the offsets, or was interrupted, reads the history and passes on what is missing before it goes on.

**Each message goes to Redis on its own.** With Redis on the same machine, to collect those that come at the same time and send them together saved at most 4% of the CPU time of a node close to its limit, and nothing below that. The price is that [Redis has more to do](../../reference/performance/#two-nodes-with-redis).

**`TCP_NODELAY` stays off for the connections to Redis.** That is the default of the `redis` crate. So the system holds a small command back until the bytes sent before it are acknowledged, and then sends all that have come since together. It does not wait for the answers. At 20,000 messages per second in 1,000 channels with 10 subscribers each, and a simulated network of 0.25 ms to Redis and back, the option lowered the median latency from 0.69 ms to 0.38 ms. But the nodes needed 1.5 times the CPU time, and Redis almost 6 times. With Redis on the same machine, it changed neither the median latency nor the CPU time at this rate, but close to the limit of a node, it raised the median latency of messages that clients publish by up to a millisecond. It is worth measuring again when Redis is further away and latency matters more than CPU time, or when the crate can collect commands itself.

**All commands of a node share one connection.** Only what it listens to comes over another. With Redis on the same machine and `TCP_NODELAY` on, there was no gain from a second one for background writes, which was only tried with presence, from larger buffers, or from commands without a timer each. Whether messages wait while a node writes a lot in the background, such as after an interruption, was not measured.

**A broadcast has up to 8 messages on the way to Redis.** Otherwise it would wait for Redis once for each of its channels, which can be thousands. The broadcasts of a parallel batch share this number, so that one request cannot keep Redis busy for everybody else. Of large messages, there are only as many as fit into 4 MiB together, but at least one for each broadcast. They have to arrive within 3 seconds, or the node gives up its connection to Redis.

**A message goes only to nodes with subscribers.** A node listens in Redis to each channel that has some on this node, and to nothing else. When a client subscribes, the node first listens and then reads the history, so nothing is lost in between.

**Channels without a history learn about a gap too.** Nobody can bring back their messages after an interruption. So their subscribers have to subscribe again, which tells the app that something may be missing. They do so over ten seconds, and not all at once. The same goes for those who learn who comes and goes, because no history has that.

**Who comes and goes is a part of the presence.** When a node crashes, or a client leaves while its node has no Redis, another node has to say that the client is gone. It only knows that from the presence. Without it, others would see the client for ever, and nothing would tell them that something is missing. So the option `join_leave` needs `presence`, with one node too, because the same settings should mean the same everywhere. Who may read the presence is an option of its own, so no app has to show more for this.

**Clients stay connected when messages are missing in a channel that the server has chosen.** They cannot subscribe to it again themselves. To disconnect them would be simpler, but then each short interruption would bring all of them back at once. So the server ends the subscription and begins a new one, and tells the client both. Only the position is new. Others do not see that somebody leaves and comes, which would be very many messages in a large channel, and what the client does there goes on. It gets what comes from then on, and the app loads the rest from the backend, as after every gap. The client hears nothing before the server knows the new position. If that fails, the connection ends, and the client still has its old position, from which it can recover. It ends as well when more is lost before the client has the new position. Otherwise this could go on forever.

**A history belongs to one run of Redis.** After a restart, or when another server takes over, Redis can have an older state, and would give offsets to new messages that others already had. Nobody would notice that anything is missing. So with another run, all channels get a new epoch.

**Connections stay while Redis is gone.** No other node could do better, and all clients would come back at once. But nobody can publish or subscribe then, not even on the same node. Otherwise the nodes would have different histories afterwards, and one of them would have to be wrong.

**A slow Redis is a broken one.** A command that takes longer than 3 seconds ends the connection to it, because clients would otherwise wait without knowing for what.

**A full Redis stops only what needs memory for new messages.** Each script says whether it may go over the limit. Those that say who is there and that a node is alive may, because they write little, and because all nodes would count as crashed without them. A message for a history may not, and neither may an idempotency key. What Redis has refused fails for whoever has asked for it, and does not end the connection of the node.

**What the server API does to a user has to reach every node.** To take away the access of a user is of no use if the node with the connection does not hear it. So every node answers when all its connections know of it, and without one of the answers, the caller learns that it has to try again. To count the listeners in Redis is not enough, because it also counts connections that are dead without anybody knowing.

**A node that has missed what the server API did sends its clients away.** Others wait only 15 seconds for a node without Redis. After that, the backend can take away the access of a user although the node with the connection does not hear it. Redis counts these calls, so the node sees that it has missed some when it is back. It cannot know which, and Redis would need much memory to keep them for something so rare. So all clients of this node connect again, spread over ten seconds, and what they may do is checked again. A node that has missed nothing keeps its clients. When Redis has restarted, it may no longer know all nodes, so these calls fail for ten seconds after the first of them is back. Otherwise that one would think that it is alone. One case stays open, because it takes two failures at once: Redis loses its data, or gets older ones, while a node that has missed a call is still away. Nothing tells the node about it then.

**Requests for the clients of another node have a limit.** A client without WebSocket can send its requests to any node, which passes them on through Redis. Somebody could do that with invented sessions and fill the queues of all nodes. So at most 4 MiB of one node are on the way at a time, and further requests get the status `503`.

**There is one server with Redis, and no cluster.** The scripts change what belongs to a channel and what belongs to a node in one step. In a cluster, these are on different servers.

**Statuses of others are as old as their last message.** A node remembers the statuses that its clients watch, and gets only the changes. A status that a user has on two nodes is combined by a script, so all nodes come to the same result.

**Nobody is offline at first sight after an interruption.** When Redis has lost its data, the node that is back first finds no user of the others. So it asks again after ten seconds before it tells anybody that a user has gone.

**Redis never forgets a hidden user to save memory.** Whoever wants to be hidden would be visible with the next connection. A last active time is not worth that much, so it goes after 30 days, or earlier when the memory is full.

## Webhooks

**An event tells a state.** The server compares what is true with what the backend knows, and sends the difference. A list of everything that has happened would grow for as long as the backend is down, and the backend would then have to read old news to find out what is true.

**Nothing is given up, and nothing is sent twice at the same time.** Since the last event about a channel or a user has to be true, the server tries again until the backend has it. It waits for the answer before it says something else about the same one, so an older event cannot arrive after a newer one.

**The backend learns the truth about hidden users.** It was the one that hid them.

**An empty channel waits before it counts as empty.** Otherwise each reload of a page would cause two events.

## Security

**A server without origins lets no web page in.** Browsers send the cookies of a user with a WebSocket, whatever page opens it. A page from the same host is an exception, which browsers mark in a header that pages cannot set.

**Tokens are checked with the library that also does TLS.** It verifies every algorithm that identity providers use. A HMAC secret needs 32 bytes, because everybody with a token can guess a shorter one on their own computer.

**A token whose key is unknown counts as expired.** An identity provider may use a new key a moment before it publishes it, and clients get a new token after this error. The error for an invalid one would keep them away.

**Each question has its own limit of requests.** If all shared one, a slow method of the app would keep clients from connecting.

**A backend that is down ends nothing.** When it cannot say whether a connection may stay, the connection gets another minute. Otherwise a short failure would disconnect everybody, and all of them would come back at once.

**Payloads from clients are checked before they are sent to the backend.** They are inserted into the JSON of a question as they are, so anything else than one JSON value could add fields to it.

**A personal channel must be personal.** The server does not start when the namespace for them lets every client subscribe, publish, or read the history or the presence.

**API keys are stored as SHA-256.** The configuration holds no key that works. They are long random values, so a slow hash would add only load.

**Problems of the configuration never quote a value**, because it can be a secret. They name the setting, the line and what was expected there, and only the names of namespaces and keys.
