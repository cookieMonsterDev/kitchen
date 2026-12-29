---
title: Channels
description: Name channels, decide who may use them, and use history, recovery and presence.
order: 3
---

A channel is a name to which messages are published. It needs no setup: it exists as soon as somebody uses it.

## Namespaces

What a channel can do depends on its namespace, the part of the name before the first colon. `chat:room-1` is in the namespace `chat`, and `news` in `default`:

```toml
# SOUS_REALTIME_NAMESPACES
[default]
subscribe = "everyone"

[chat]
publish = "subscribers"
presence = true
history_size = 100
history_ttl = "10m"
```

Everything is off until a namespace turns it on. Here, `chat` does not say who may `subscribe`, so a client needs a [token](../authentication/#token-for-a-subscription) for each of its channels. A channel in a namespace that is not configured does not exist. [Configuration](../../reference/configuration/#namespaces) has all options.

## Who may do what

Four options decide which clients may do something in the channels of a namespace: `subscribe`, `publish`, `read_history` and `read_presence`. Each has one of these values:

| Value | Which clients |
| --- | --- |
| `"nobody"` | None. This is the default |
| `"subscribers"` | Those that are subscribed to the channel. Not for `subscribe` |
| `"users"` | Those with a user, so all that are not anonymous |
| `"everyone"` | All, also anonymous ones |
| `"backend"` | [Your backend](../authentication/#ask-your-backend) decides each time. Only for `subscribe` and `publish` |

Your backend itself can always do everything with the [server API](../../reference/api/).

Subscribers can get the last messages of a channel even if `read_history` is `"nobody"`, because of [recovery](#history-and-recovery).

## Who may subscribe

The first line that fits the client and the channel decides:

| | May subscribe |
| --- | --- |
| The client sends a [token for the channel](../authentication/#token-for-a-subscription) | If the token is valid |
| The name has a `#`, and the namespace has `user_limited_channels = true` | The users after the `#`, separated by commas: `dialog:#42,7` is for the users 42 and 7 |
| Any other | As the option `subscribe` of the namespace says |

So a client that sends no token gets in wherever `subscribe` lets it in. Where only a token should count, leave this option out.

## Channels that the server chooses

A client can be subscribed without asking for it:

- when it connects, with `channels` or `subs` in its [token](../authentication/#claims-of-a-connection) or in the answer of your backend
- at any time, with [`subscribe`](../../reference/api/#subscribe) of the server API
- to a channel of its own, `#<user>`, when `SOUS_REALTIME_PERSONAL_CHANNEL_NAMESPACE` names a namespace. With the namespace `me`, user 42 gets `me:#42`

Their messages arrive as `push.pub` frames with the channel name, and with [`createClient`](../clients/#reusable-websocket-client) they are emitted on the client itself: `client.on("publication", (context) => …)`.

The namespace of personal channels must not open them to others, or the server does not start: `publish`, `read_history` and `read_presence` cannot be `"users"` or `"everyone"`, and `subscribe` can be one of these only together with `user_limited_channels = true`. A user gets no such channel when its name would be too long or not ASCII, or when the ID has a comma, because the name would then stand for several users.

A client cannot subscribe to them again itself. So the server does it when messages may be missing, for example after [Redis was gone](../hosting/#when-something-fails), and the client stays connected. The client gets its events `unsubscribed` and `subscribed` then, but not again the `data` that came with the first subscription, except for the current state of [activity](../activity/#follow-what-others-do) and [statuses](../status/). Load the state of the others whenever nothing was recovered:

```js
client.on("subscribed", (context) => {
  if (!context.recovered) {
    // The channel is new for the client, or messages may be missing.
    // Load the current state of context.channel from your backend.
  }
});
```

## Publish

Publish from your backend with the [server API](../../reference/api/#publish). It is the usual way: your backend checks and stores a message before others see it.

Clients can publish too, if the option `publish` of the namespace allows it. With `"backend"`, your backend decides about each message and can change it. Others then see who published: `info` in the publication has the `user`, the ID of the connection as `client`, and its `info` as `conn_info`.

The data must be JSON. A namespace with `data_format = "binary"` takes anything, and only clients with Protobuf can receive that.

## History and recovery

With `history_size` and `history_ttl`, a channel keeps its last messages. A message is gone when there are `history_size` newer ones, or when it is older than `history_ttl`.

Every message in the history has an offset, which grows by one. Clients remember the offset of the last message they got, together with the epoch, which names this run of offsets. After a lost connection, the client sends `recover: true`, `epoch` and `offset` in `subscribe`, and the server answers with everything that the client missed. This works in every namespace with a history, unless it has `recovery = false`.

```js
subscription.on("subscribed", (context) => {
  if (context.was_recovering && !context.recovered) {
    // Too much was missed. Load the current state from your backend.
  }
});
```

Recovery is not possible when a missed message is gone from the history, when more than `max_recovered` were missed or they are larger than [`SOUS_REALTIME_MAX_WAITING_BYTES`](../../reference/configuration/#limits) together, or when the epoch has changed. The client always learns about that, as above.

The server cannot know whether a client really had the position from which it wants to go on. So whoever may subscribe can also get up to `max_recovered` earlier messages. Set `recovery = false` where somebody who has just come must not read what was written before.

What is guaranteed:

- **Live messages arrive at most once.** Without a history, a client misses those that come while it is not connected. It gets the event `subscribed` when it is back, and can then load the current state from your backend.
- **With recovery, there is no silent gap.** A client gets all messages in order, or learns that it could not.
- **A lost history is noticed too.** It is in the memory of the node, or in that of Redis with [several nodes](../hosting/#run-several-nodes), and is gone when that restarts. The epoch is then another one, so clients learn that they could not recover.

It is not a database. Keep what matters in yours, and use the history to bridge short interruptions.

A client can also [read the history](../clients/#commands) itself with the `history` command, if `read_history` allows it. An answer can have fewer messages than the client asked for, because its size is limited too. So a short answer is not the end, but an empty one is. A client that reads from old to new is also at the end when it got the message with the `offset` of the answer.

## Presence

With `presence = true`, the server knows who is subscribed to a channel. Your backend reads it with [`presence` and `presence_stats`](../../reference/api/#presence), and clients can with the `presence` and `presence_stats` commands if `read_presence` allows it:

```js
const { presence } = await subscription.presence();
const { num_clients, num_users } = await subscription.presenceStats();
```

`presence` has an entry for each connection, with its `user`, and its `info` as `conn_info`. A user with two devices is there twice.

Subscribers can also be told when somebody comes or goes: with `join_leave = "requested"` those that ask for it with `join_leave: true` in `subscribe`, and with `join_leave = "always"` all of them. In a channel with many subscribers, every one of them then gets a message for each change, so use it for small channels.

`join_leave` needs `presence = true`, because only the presence can tell that a client is gone when its node has crashed. Clients still cannot read the presence unless `read_presence` allows it.
