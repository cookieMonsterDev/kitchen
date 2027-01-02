---
title: Design decisions
description: Choices that are not obvious from the code of sous-push, with the reason and the price of each.
order: 1
---

Choices that are not obvious from the code, with the reason for each and what it costs.

## Explanations

**One function decides about every delivery.** For a message, a user and a device, [`decision.rs`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/src/decision.rs) says send, wait until a time, or end. Sending, retries and the preview all ask it, so they cannot disagree. It reads no clock, no database and no state of its own: what it needs is handed to it. The price is that everything must be loaded before the question, also facts that a rule then does not need.

**No delay and no failure exists without a reason.** The type of the decision has no way to wait or stop without one. Reasons are a fixed list in the code. Their codes are stored and used by the programs of others, so a code never changes. The price is a list that has to be kept up: a test compares it with the [page of reasons](../../reference/reasons/).

**A normal story is not stored.** That a message was queued, sent and accepted follows from the times in other columns. Only what is unusual adds entries. The story of a message that just works therefore costs no write of its own. For the same reason, there are no entries about the normal steps inside the server.

**A story holds no content, no addresses and no text of a provider.** It lives longer than the message, and support teams read it. From the answer of a provider it takes only words that the provider documents, or the number of the status. The price is that an unknown answer shows up as `unexpected_answer` with nothing but its status.

**A preview names what it cannot know.** The answer of a provider and the state of other nodes are only known later. A preview that kept quiet about that would be believed. The same goes for "why not": when the records were deleted, the answer is "unknown" and not a guess.

**The preview does not count.** It changes nothing in the database. It is a request like any other for the limit of an API key, but takes nothing from the limits for recipients and for users. So nobody has to choose between looking and sending.

## Database

**SQLite is the default for one node, and PostgreSQL the choice for several.** With SQLite there is no database server to run. The price is that another node cannot share the work or take it over.

**A message is stored before the answer to the backend, and sent from memory.** Many requests share one transaction, so the disk does not limit the number of messages. The node that accepted a message already holds it when it is stored, and does not have to look for it. When its memory is full, it stores the message without holding it, and takes it later. The price is that each request waits for the disk.

**Open messages and finished ones have their own tables.** A message that ends is deleted from the one and written to the other, without its text. Texts can then not be forgotten in old rows, the table of open messages stays small, and nothing in the history ever changes. The price is that reading a message asks two tables.

**A delivery gets its row when it ends.** One row at the start and a change at the end would double the writes. Only a delivery that has to wait gets a row before, with its reason. The price is paid after a crash: what was on the way has no record, and is [sent again](../../guides/sending/#when-a-message-can-arrive-twice).

**A node has one lease for all its work.** It renews a single row, and the rows it works on name the node. A lease for each message would mean a write for each one, again and again. The price: when a node crashes, all of its messages wait until its lease ends, 30 seconds by default, and login codes wait too. A shorter lease makes this better, and makes short trouble with the database worse.

**Rows travel as one JSON text for each statement.** One statement then stores or reads up to a thousand rows, with the same driver for both databases. Nothing on the way of a message runs a statement for each message. The price is that the SQL is harder to read, and that some statements exist twice, because SQLite and PostgreSQL read JSON differently.

**PostgreSQL nodes write at the same time.** They take rows with `SKIP LOCKED` and need no lock for all, and each node has separate connections for urgent messages, new messages, results and everything else. So a second node adds speed. The price is that two transactions can get in each other's way. PostgreSQL then ends one of them, and sous-push repeats it.

**With SQLite, a node writes through one connection.** The database allows only one writer. Queueing in the process is fair and lets urgent messages go first, while competing connections would wait without any order.

**PostgreSQL may not use hash joins and full scans for the batches.** With a small or new table it planned to read all of it, and it keeps such a plan while the table grows. The settings only hold for the connections of these statements. The price is that a batch against a tiny table is a little slower than it could be.

**There is no index of the users of deliveries.** Each new row would change a random page of it, which would cost more than everything else that is written for a message. The price is that the [list of messages of one user](../../guides/stories-and-preview/#find-a-message) reads backwards through all messages and can have short pages. Asking about one message and one user needs no such index.

**SQLite is built with two options of its own**, in [`.cargo/config.toml`](https://github.com/cookieMonsterDev/kitchen/blob/master/.cargo/config.toml). By default it counts its memory under a lock for the whole process, for which all connections wait, and it plans a statement again whenever a bound value may change the plan. `SQLITE_DEFAULT_MEMSTATUS=0` and `SQLITE_ENABLE_QPSG` turn both off. The price is that a query must write out a value from the condition of a partial index instead of binding it.

**Records are deleted after 30 days by default.** Each message leaves a row for each device, so without a limit the database would grow forever. Whoever needs the stories for longer sets [`SOUS_PUSH_RETENTION_DAYS`](../../reference/configuration/#retention).

**Deleting a user can take a day and longer.** Finding all deliveries of one user means reading all of them. One pass, at most once in 24 hours, does it for all users who were deleted since the last one. The devices go at once, so nothing is sent in the meantime.

## Sending

**Urgent messages have their own way through everything that is shared.** Places in memory, the order of transactions, the reading of devices, the limit of a provider and the streams of a connection each keep a part for them. One place without that would be enough to hold up a login code behind a large batch. The price is capacity that other messages cannot use.

**Connections fetch their work.** Each takes as many deliveries as it can send now, urgent ones first. If work were handed out in advance, an urgent message could be stuck in the queue of a slow connection.

**HTTP/2 is used directly, with the crate `h2`.** In a prototype, a general HTTP client needed several times the computing time for each request, for things that a sender of many small requests to one host does not need. The price is that sous-push has to open, watch and replace its connections itself. Everything else, such as webhooks and the login at Google, uses the usual client.

**A payload is built once for each message and provider.** For each device, only the address and the credentials change. With Web Push, each browser also has a key of its own, so there the encryption is work for each device.

**Results wait for a moment.** The first one waits 25 milliseconds for others, and all are stored in one transaction. The price is that a webhook comes that much later, and that a few more deliveries are repeated after a crash.

**All memory has a limit.** Requests, messages, deliveries and events are counted in pieces and in bytes. What does not fit waits in the database, and its story says why, or it is refused with `503`. So a large batch makes others wait and does not end the process.

**A long wait is a row, a short one stays in memory.** When a delivery has to wait for more than two seconds, it goes to the database. So an outage of a provider does not fill the memory, and the reason for the wait can be read while it lasts.

**A provider that fails is paused.** When more than half of its answers in ten seconds are failures, and there were at least 20, or 10 from an unknown push server, nothing more goes there for a while. Then single deliveries find out whether it works again. The price is that some messages wait although the provider might have taken them.

**A wait that would end after the expiry is a failure now.** The outcome is certain, and the backend can still send an email. The price is that a message fails although the provider might have recovered earlier than it said.

**"Only when needed" always waits.** A message for a user who is online could end at once, but then nobody would see it when the user closes the app a second later. One for a user who is offline could go at once, but then an app that is just being opened shows it twice. So the question is asked once, at the end of a wait, for the user and not for each device. The price is a delay for everybody.

**What sous-realtime says holds until it says something else.** It tells only when a user comes or goes. With the short time that counts for reports of a backend, everyone would be offline after two minutes. The limit of 24 hours is for an event that is lost. The price is that such a user gets no push of this kind for a day.

**`message.fallback` is stored as an event with a later time.** It needs no table and no task that looks for messages that nobody opened, and it survives a restart like every event. Whoever opens the message deletes the event. Its ID comes from the message and the user, and the results of the user say whether there was one already, so there is never a second. The price is that events that may never be sent are in the list of those that wait.

**What was read travels with the next notification.** Apple delivers only a few silent updates and promises none, so they cannot be the only way. sous-push does not remember which device has cleared what: that would be a row for each device and message, and clearing twice does no harm. So the user has one short list, and every notification of the next day carries it. The price is up to about 500 bytes in these notifications.

**A message that is read on its way is looked at again.** The node that sends it may be another one, and its request cannot be called back. A row for each such report would need a task that looks for it all the time, so the node that got the report repeats it a few times from memory. The price is that a node that stops within these two minutes sends no silent update, and the next notification clears the message.

**A message can have at most 1,000 users.** Each device gets a story, so a message has to stay small enough to be stored and read in one piece. More users are more messages, which one request can carry.

## Campaigns

**A campaign keeps counts, and no row for each device.** A million rows would cost more than sending does, and nobody reads them. The price is that the question about one user often has no certain answer.

**"Why not" of a campaign says when it does not know.** How far a campaign came is stored. The rest comes from the rules of sending, which run again with the facts of now, and it only counts when no fact changed after the start. A likely answer without this limit would be wrong just when support needs it, because somebody has just changed something. The price is that the answer is "unknown" after each change of a device.

**Each provider has a part of a campaign for itself.** The part has its own place in the audience, its own speed and its own reason to wait. So a provider that is down does not hold up the others. The price is that the devices are read once for each provider.

**The place of a part is stored together with its batches.** One transaction does both, and only for a node that has seen the last place. Two nodes can then read the same page, but only one of them sends it, and no node has to be in charge.

**The preview of a campaign makes real batches.** They go through the same decision as when they are sent, at the time when their part would come to them. The preview stops after 5 seconds and says so. An estimate from a sample would be faster, and wrong for filters that match few devices.

**One node tells the progress.** Each node looks every 5 seconds for campaigns whose time has come, and moves this time on in the transaction that stores the event. The last counts are in the row of the campaign, so a node that did not tell them also knows whether something changed.

**A pause lets about a second of sending go on.** Batches that a node has in memory are not taken back. That would need a way through every connection, for a second that nobody notices.

## Providers

**After an error, Apple gets 15 minutes.** Apple asks for this when it answers with `500` or `503`. A setting for each app shortens it. A request that Apple did not look at, because the connection was closing, is repeated at once.

**Refused credentials do not end messages.** A wrong or expired key is often repaired within minutes, and the messages then go out. An alert tells the backend at once. Only a message that would expire before the next try fails. With Web Push, a refusal can also be the fault of one browser that subscribed with another key. So that delivery fails, and only many refusals in a row count as a problem of the app.

**Only a clear answer removes a device.** Providers use the same error for an address that is wrong, for one that belongs to another app, and for a mistake in the request. After such an answer the device stays, and many of them raise an alert. If sous-push removed them, a wrong key in the configuration could delete all devices of an app. The price is that some useless addresses stay and fail again.

**An unknown push server has to earn trust.** With Web Push, `404` means that the subscription is gone. A broken proxy in front of a small server says the same for everything. For servers other than those of the large browsers, the device is only removed if the same server accepted another message in the last ten minutes.

**A repeat has the same identifiers as the first try.** They come from the message, or from its replace key. Apple, Android and browsers then replace the first notification. Sending exactly once is not possible: when an answer is lost, nobody knows whether the message arrived.

**Windows can take a message and drop it.** The push service of Windows, which Edge uses, then answers with success and says so in a header. sous-push reads that header, and the delivery does not count as accepted.

**A browser's key is chosen by its registration.** A subscription only works with the key that the site used for it. While an app changes its key, it has two, so each registration has to name its own. Trying one after the other would cost requests, and a refusal would no longer say that the credentials are wrong.

**Endpoints of browsers are not trusted.** Whoever registers a device names a host, and could point it at your own network. sous-push looks up the name, refuses private addresses, connects to exactly the address it checked, and follows no redirect. Servers in your own network have to be [allowed](../../reference/configuration/).

**Signing and encryption use `aws-lc-rs` directly.** It is in the program for TLS anyway. The formats around it are short and come with test data in their standards, so another crate for tokens or for Web Push would add more than it saves.

**Direct transport uses WebSocket, not MQTT.** `GET /v1/client/socket` shares the existing HTTP/1.1 listener, client token verification, admission limits, and reverse-proxy TLS termination with the rest of the API, and needs no separate TCP port or MQTT broker state machine. Every platform has a standard WebSocket client, and a single JSON acknowledgement (`{"received": "<id>"}`) gives exact per-message confirmation while reusing the existing `waiting` table (`device_offline`) for offline storage. The price is that clients expecting an MQTT broker cannot connect directly without a WebSocket bridge.

**UnifiedPush endpoint confirmation is off by default, and known distributors are configured by origin.** Optional confirmation (`confirm = true`) sends an urgent internal push carrying a 256-bit random code (stored only as a SHA-256 hash) so abusive clients cannot point sous-push at third-party servers, while staying out of user message history and webhooks. Keeping it off by default matches every other optional feature. Listing operator-trusted distributors in `unified_push.known_servers` exempts them from the 16-place unknown-server cap while keeping full SSRF address checks.

**KaiOS 2.5 uses draft-04 `aesgcm` only when the device registers so.** KaiOS 3.0 and 4.0 support standard RFC 8291 (`aes128gcm`), which stays the default so modern devices need no extra field. KaiOS 2.5 devices (Gecko 48) register with `"encoding": "aesgcm"` and receive draft-04 `Encryption` and `Crypto-Key` headers with standard RFC 8292 VAPID authorization.

## Devices

**The ID of a device belongs to its user.** If it were unique for the whole app, somebody who guesses the ID of another person's device could take it over, and with it their messages. The price is that an app that switches accounts registers its device again.

**Users are not created.** A user is an ID that a device or a message names. The backend has a list of users already, and a second one could only differ from it. The price is that sous-push cannot say whether an ID is a typing mistake: it has no device, and that is all it knows.

**A registration replaces everything.** Changing single fields would leave old values behind that nobody meant to keep. The price is that the app has to send all fields each time.

**The environment of an Apple token has no default.** The token does not show it, and a wrong one is only noticed when the first message fails. So the app has to say it.

**An app proves who its user is with a token of your backend.** The backend signs it and does not have to ask sous-push. The token names one user and ends soon, so a stolen one is of little use. The price is that a token cannot be called back before it ends.

**An import never changes what is here.** A row is stored only when neither its device nor its address is known. So an import needs no state: a repeat after an error is harmless, and an old file cannot undo what an app has registered since. The price is that a mistake in a file is not corrected by importing it again.

**The ID of an imported device comes from its address.** It is a part of a hash, so it is the same in each run and does not show the address. With a random ID, a device that was removed would come back with each run.

**Topics from Firebase go to the user, not to the device.** The app registers later with an ID of its own, and the topics of the imported device would then be lost. The price is that the other devices of the user get them too.

**The import reads topics only with the FCM HTTP v1 API.** Google's Instance ID API gives the topics of a device too, but it is deprecated and ends on September 29, 2027. The price is one request for each device.

**An import stores topics together with the device.** If the topics cannot be read, the device is not stored either. Otherwise a repeat would find the device known, and its topics would be missing forever.

## API and configuration

**Apps and their credentials are in the configuration.** Credentials then never touch the database, and a copy of the database contains none. The price is that a new app or a new key needs a restart of the nodes.

**What is off says how to turn it on.** A request for a provider that the app does not have gets `409` with the code `feature_off` and the name of the setting. `404` would look like a wrong address. What is off starts no task and adds no query.

**A batch is accepted as a whole, or not at all.** A backend would have to find out which part of a request to repeat, and the program for that usually has mistakes. The price is that one wrong message stops the others of its request, so the error names it.

**Events come in batches, and success is not told by default.** At full speed, a webhook for each message would cost your backend more than sending costs sous-push. Problems are told, and that a message was accepted only if a [webhook](../../guides/webhooks/) asks for it. A message counts as accepted when a provider took it for at least one device. The price is that no event names another device for which it failed. A removed device and a provider with a problem have events of their own.
