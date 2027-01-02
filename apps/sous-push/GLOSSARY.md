# sous-push glossary

The domain language of this app. Use these words in code, docs, and reviews.

## Apps and devices

**App**:
One mobile or web app that this server sends for, with its own credentials, settings and users. It is in the configuration.
_Avoid_: project, tenant, client

**User**:
A person in the product of the backend, known by the ID that the backend chose. A user has one or more devices.
_Avoid_: recipient (which can be a device), subscriber, account

**Device**:
One installation of an app on one phone, browser or computer, with a stable ID and at most one address.
_Avoid_: endpoint, client, registration

**Address**:
What a provider needs to reach a device: a token, a Firebase installation ID, or an endpoint with keys.
_Avoid_: token (which only some providers have)

**Registration**:
The app or the backend telling the current address and facts of a device. It repeats at each start of the app.
_Avoid_: subscription (which is to a topic), enrolment

**Import**:
Storing the devices that another server has sent to through Firebase. It adds what is not known, and never changes a registration.
_Avoid_: migration (which is of the database), sync

**Client token**:
A signed token with which an app or a web page registers its own devices, only for the user in it. "Client" means this installation when it calls the API itself, as in `/v1/client/devices`.
_Avoid_: session, access token (which a provider gives to this server)

**Removed device**:
A device whose address no longer works or was given up. It keeps its ID and the reason, but not its address, until retention deletes it.
_Avoid_: dead device, tombstone, invalid token

**Erasure**:
Deleting everything about one user.
_Avoid_: purge, GDPR delete

## Messages

**Message**:
One request to notify named users or devices, with one content. It is **open** until each of its deliveries has ended, and then **finished**.
_Avoid_: notification (which a device shows), push, job

**Recipient**:
A user or a device that a message names, or that is in the audience of a campaign.
_Avoid_: target, destination

**Delivery**:
One message for one device. It ends **accepted**, **failed** or **stopped**.
_Avoid_: push, attempt (a delivery can have several tries)

**Accepted**:
Said of a delivery that the provider took. It does not mean that the device got or showed it.
_Avoid_: delivered, sent successfully

**Stopped**:
Said of a delivery that a rule, a request or time ended before the provider had it: it was skipped, cancelled, expired or replaced.
_Avoid_: dropped, suppressed, filtered

**Try**:
One request to a provider for one delivery.
_Avoid_: attempt, send

**Wait**:
A delivery that cannot go out now. It is stored with its reason, its tries so far and the time when it is due. A wait can also be for a user, whose devices are looked up when it is over.
_Avoid_: parked delivery, retry (a delivery can wait before its first try)

**Urgency**:
How soon the backend wants a message to arrive: `low`, `normal` or `urgent`. The provider is told too.
_Avoid_: priority (which is the word of Apple and Google)

**Replace key**:
A name chosen by the backend. A newer message with the same key replaces the older notification.
_Avoid_: collapse key, tag (names of Google)

## Sending

**Provider**:
The service that brings messages to a kind of device: APNs, FCM, a Web Push service (including UnifiedPush and KaiOS), Huawei HMS, HarmonyOS Push Kit, Ubuntu Touch, WNS or direct transport.
_Avoid_: platform (which is the system of the device), gateway, vendor

**Direct transport**:
A persistent WebSocket from a device to sous-push, used where there is no system push service or UnifiedPush distributor.
_Avoid_: live channel, stream

**Known server**:
An origin of a UnifiedPush distributor named in the configuration, so it is not held to the limit for unknown push servers.
_Avoid_: allowlisted server, trusted relay

**Endpoint confirmation**:
A one-time code sent to a new or changed UnifiedPush endpoint that the app returns to prove it owns the address.
_Avoid_: verification push, challenge

**Delivery receipt**:
A signed callback from Huawei telling whether a HarmonyOS message reached a device or its address is gone.
_Avoid_: webhook (which sous-push sends to your backend), ack

**Target**:
One provider with one set of credentials and one host. Connections, limits and pauses belong to it, so that one target cannot stop another.
_Avoid_: channel, route

**Stranger**:
A push server that a device named and that is none of the known push services. The documentation says "a push server that sous-push does not know". It gets only a small part of what all targets share.
_Avoid_: custom push server, foreign server

**Speed of a provider**:
How many messages a target takes at a time, which depends on how fast it answers. A preview cannot know it, so it names the assumption `target_state_of_this_node` when a message has too many devices to send all at once.
_Avoid_: rate limit (which a provider sets), throughput

**VAPID key**:
The key that proves to push services for browsers which app sends. A browser takes messages only from the key it subscribed with, so without that key a delivery fails with the reason `vapid_key_missing`.
_Avoid_: server key, application server key (the name in browsers)

**Lane**:
The capacity that work uses on a node: urgent, direct or campaign. Everything that lanes share serves urgent work first and keeps a part of itself for it.
_Avoid_: queue, priority class

**Lease**:
The right of a node to work on something for a limited time. A node has one, and its rows name it.
_Avoid_: lock, claim

**Alert**:
A problem of a target that a person has to solve, such as refused credentials.
_Avoid_: incident, warning

## Explanations

**Reason**:
A stable code with a sentence and, where possible, a remedy. Each delay has one, and each end that is not accepted.
_Avoid_: error, cause, status text

**Story**:
What happened to a message or a delivery and when, as entries with a step, a time and a reason.
_Avoid_: log, history, timeline, audit trail

**Preview**:
The answer of a request that runs all rules and sends nothing.
_Avoid_: dry run, simulation, test send

**Assumption**:
A fact that a preview had to take for granted, because only the future or the provider knows it.
_Avoid_: warning

**Why not**:
The question why a user did not get a message or a campaign, and its answer.
_Avoid_: debug, trace

## Campaigns

**Topic**:
A named list of users and devices, stored in this server.
_Avoid_: channel, segment

**Segment**:
A named filter on facts of devices.
_Avoid_: audience (which is any choice of recipients), cohort

**Audience**:
Who a campaign is for: a topic, a segment, a filter or everyone.
_Avoid_: target group

**Campaign**:
One content for an audience, sent in batches. It has a speed and a progress, and can be paused and cancelled.
_Avoid_: broadcast (Apple's word for Live Activities), blast, bulk message

**Batch**:
Several things that are done together: the messages of one request, deliveries that are stored in one transaction, or up to 1,000 devices of a campaign.
_Avoid_: chunk, page, job

**Part**:
What a campaign does with one provider, and at a local time also for one moment at which it is that time somewhere. It has its own place in the audience and its own reason to wait.
_Avoid_: pass, wave, shard

**Speed**:
How many devices a campaign reaches in a minute with each provider.
_Avoid_: rate, throttle

**Progress**:
The counts of a running campaign, which its event tells about every 10 seconds while they change.
_Avoid_: percentage (nobody knows the size of an audience before its end)

**Certainty**:
How much an answer to "why not" is worth: recorded, derived from facts that have not changed, or unknown.
_Avoid_: confidence, probability

## Rules

**Category**:
The kind of a message in the product of the backend, such as `orders`. Users can turn it off unless it is required.
_Avoid_: type, topic, channel

**Quiet hours**:
A user's night, in which messages that are not urgent wait or are skipped.
_Avoid_: do not disturb

**Frequency limit**:
How many messages of a category a user gets at most in a period. Urgent messages do not have it.
_Avoid_: throttle, rate limit (which a provider has)

**Grouping**:
Combining the messages that a user gets within a short time into one.
_Avoid_: digest, batching

**Only when needed**:
A message that waits a moment, and is sent only if its user is not online then.
_Avoid_: smart delivery, suppression

**Online**:
Said of a user of whom the backend or sous-realtime reported that they are using the app. It ends with a newer report, or when the report is too old to count.
_Avoid_: present, active, connected (which a device with direct transport is)

**Fallback**:
Telling the backend that a message did not reach its user or was not opened in time, so that it can use another way.
_Avoid_: escalation, second channel

**Read**:
Said of a message that its user has seen on some device or in the app, as the app or the backend reported. It is then not needed anywhere else.
_Avoid_: seen, opened (which is about a tap on the notification)

**Clear**:
Taking a notification away from the screen of a device because the message was read elsewhere.
_Avoid_: dismiss, revoke, delete

**Silent update**:
A message that shows nothing and only tells the app something, such as what to clear.
_Avoid_: background push, data message

## Content and privacy

**Template**:
Stored message texts with named variables in several languages and a fallback language.
_Avoid_: layout, preset

**Preference**:
Whether a user wants messages of a category. Required categories cannot be turned off.
_Avoid_: opt-in, subscription (which is to a topic)

**Live Activity**:
An ongoing update on the Lock Screen or Dynamic Island of an iPhone or iPad, driven through Apple with its own start and update tokens or a broadcast channel.
_Avoid_: widget, persistent notification

**Broadcast channel**:
An Apple channel that delivers one Live Activity update to many devices at once.
_Avoid_: topic (which is stored in sous-push), multicast group

**Tracking token**:
A signed token embedded in a notification so an app can report when it was delivered or opened without signing in.
_Avoid_: client token (which authenticates device API calls), receipt token

**Sealed payload**:
Encrypted notification content carried inside `sous_push.sealed`, either encrypted per device by sous-push with RFC 8291 or encrypted by your backend and passed through untouched.
_Avoid_: ciphertext blob, opaque message

**Neutral text**:
Non-sensitive placeholder text sent outside a sealed payload and shown if the app cannot decrypt it.
_Avoid_: fallback text (fallback is an alternate channel such as email or SMS), default alert

## Webhooks

**Event**:
One thing that happened, such as the end of a delivery, which the backend learns through its webhook.
_Avoid_: notification, callback

**Event batch**:
Several events that are sent to a webhook in one request.
_Avoid_: webhook, delivery (which is to a device)
