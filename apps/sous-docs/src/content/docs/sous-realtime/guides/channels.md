---
title: Channels
description: Name channels, decide who may use them, and use history, recovery and presence.
order: 2
---

A channel is a name to which messages are published. It needs no setup: it exists as soon as somebody uses it.

## Namespaces

What a channel can do depends on its namespace, the part of the name before the first colon. `chat:room-1` is in the namespace `chat`, and `news` in `default`:

```toml
# SOUS_REALTIME_NAMESPACES
[default]
allow_subscribe_for_client = true

[chat]
presence = true
history_size = 100
history_ttl = "10m"
force_recovery = true
```

Everything is off until a namespace turns it on, and a channel in a namespace that is not configured does not exist. [Configuration](../../reference/configuration/#namespaces) has all options. They have the names and the meaning of those in Centrifugo.

## Who may subscribe

The first line that fits the client and the channel decides:

| | May subscribe |
| --- | --- |
| The client sends a [token for the channel](../authentication/#token-for-a-subscription) | If the token is valid |
| The name starts with `$`, such as `$chat:room-1` | Never without a token |
| The name has a `#`, and the namespace has `allow_user_limited_channels` | The users after the `#`, separated by commas: `dialog#42,7` is for the users 42 and 7 |
| The namespace has `subscribe_proxy_enabled` | If [your backend](../authentication/#ask-your-backend) says so |
| The namespace has `allow_subscribe_for_client` | Every user, and anonymous clients with `allow_subscribe_for_anonymous` too |

## Channels that the server chooses

A client can be subscribed without asking for it:

- when it connects, with `channels` or `subs` in its [token](../authentication/#claims-of-a-connection) or in the answer of your backend
- at any time, with [`subscribe`](../../reference/api/#subscribe) of the server API
- to a channel of its own, `#<user>`, when `SOUS_REALTIME_PERSONAL_CHANNEL_NAMESPACE` names a namespace. With the namespace `me`, user 42 gets `me:#42`. A user gets none when the name would be too long or not ASCII, or would stand for several users because the ID has a comma. The server does not start when the namespace lets every client subscribe, read the history or read the presence, because users could then look into the channels of others. Use `allow_history_for_subscriber` and `allow_presence_for_subscriber` instead, and `allow_user_limited_channels` to let only the user subscribe. None of this limits who can publish: with `allow_publish_for_client`, every client can publish into the channels of all users

In the SDKs, their messages arrive at the client itself and not at a subscription: `client.on("publication", (context) => …)`.

## Publish

Publish from your backend with the [server API](../../reference/api/#publish). It is the usual way: your backend checks and stores a message before others see it.

Clients can publish too, when `allow_publish_for_client` lets all users do it, `allow_publish_for_subscriber` those who are subscribed, or `publish_proxy_enabled` asks your backend about each message. Others then see who published: the message has the user, the ID of the connection and its `info`.

The data must be JSON. A namespace with `publication_data_format = "binary"` takes anything, and only clients with Protobuf can receive that.

## History and recovery

With `history_size` and `history_ttl`, a channel keeps its last messages. A message is gone when there are `history_size` newer ones, or when it is older than `history_ttl`.

Every message in the history has an offset, which grows by one. Clients remember the offset of the last message they got, together with the epoch, which names this run of offsets. After a lost connection, the SDK sends both, and the server answers with everything that the client missed. Turn this on with `force_recovery = true`.

```js
subscription.on("subscribed", (context) => {
  if (context.wasRecovering && !context.recovered) {
    // Too much was missed. Load the current state from your backend.
  }
});
```

Recovery is not possible when a missed message is gone from the history, when more than `recovery_max_publication_limit` were missed or they are larger than [`SOUS_REALTIME_MAX_WAITING_BYTES`](../../reference/configuration/#limits) together, or when the epoch has changed. The client always learns about that, as above.

What is guaranteed:

- **Live messages arrive at most once.** Without a history, a client that is offline misses them, and does not notice.
- **With recovery, there is no silent gap.** A client gets all messages in order, or learns that it could not.
- The history is in the memory of the node, and is gone when it restarts. The epoch is then another one, so clients notice.

It is not a database. Keep what matters in yours, and use the history to bridge short interruptions.

A client can also [read the history](https://centrifugal.dev/docs/transports/client_api#history) itself, if `allow_history_for_client` or `allow_history_for_subscriber` allows it. An answer can have fewer messages than the client asked for, because its size is limited too. So a short answer is not the end, but an empty one is. A client that reads from old to new is also at the end when it got the message with the `offset` of the answer.

## Presence

With `presence = true`, the server knows who is subscribed to a channel. Your backend reads it with [`presence` and `presence_stats`](../../reference/api/#presence), and clients do with `allow_presence_for_client` or `allow_presence_for_subscriber`:

```js
const { clients } = await subscription.presence();
const { numClients, numUsers } = await subscription.presenceStats();
```

Each entry is a connection, with its user and its `info`. A user with two devices is there twice.

With `join_leave = true` as well, subscribers can be told when somebody comes or goes. A client gets these messages when it asks for them with `joinLeave: true` and may read the presence, or always with `force_push_join_leave = true`. In a channel with many subscribers, every one of them then gets a message for each change, so use it for small channels.
