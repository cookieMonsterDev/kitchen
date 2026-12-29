---
title: Activity
description: Show what others in a channel are doing right now, and never show it for longer than it lasts.
order: 4
---

Activity is what somebody is doing in a channel right now. Your app decides what that can be: `typing` in a chat, the `cursor` of a visitor on a shared board, or `printing` for a machine in a workshop. The server has no kinds of its own.

A client says what it does over the connection that it already has, without a request to your backend. The others in the channel learn it a moment later. It ends when the client says so, does not renew it in time, unsubscribes or disconnects. So nobody seems to be typing forever because one message was lost.

## Turn it on

Name the kinds in the [namespace](../channels/#namespaces) of the channels:

```toml
# SOUS_REALTIME_NAMESPACES
[board]
subscribe = "everyone"

[board.activity.cursor]
lifetime = "5s"
max_data_bytes = 64

[board.activity.drawing]
```

A namespace without kinds has no activity. [Configuration](../../reference/configuration/#activity) has all options.

## Say what a client does

A client that is subscribed to the channel calls two `rpc` commands. The server answers them itself (here with [`createClient`](../clients/#reusable-websocket-client), or as `{"id": 3, "rpc": {"method": "activity:set", "data": …}}` over any WebSocket):

```js
const board = { channel: "board:1", kind: "cursor" };
await client.rpc("activity:set", { ...board, data: { x: 10, y: 20 } });
await client.rpc("activity:clear", board);
```

`data` is optional, and can be any JSON up to `max_data_bytes`. Call `activity:set` again to change the data, or to go on for longer than the `lifetime`. The answer has both times that matter for this, in milliseconds: `lifetime_ms`, and `min_interval_ms`, the time to leave between two calls. One call may come early, and another one then fails with the error `111`.

For data that changes all the time, such as the position of a cursor, call `activity:set` with the newest data, at most every `min_interval_ms`. Also call it before `lifetime_ms` is over if the cursor should stay visible while it rests.

For everything else, this function goes on until you call the one that it returns:

```js
export function startActivity(client, channel, kind, data) {
  // If the server has chosen the channel, the client itself emits "subscribed".
  const source = client.channel(channel) ?? client;
  let isOver = false;
  let timer;
  const renew = async () => {
    const pause = await client.rpc("activity:set", { channel, kind, data }).then(
      (answer) => answer.data.lifetime_ms / 2,
      // For example because there is no connection at the moment.
      () => 1000,
    );
    if (!isOver) {
      clearTimeout(timer);
      timer = setTimeout(renew, pause);
    }
  };
  // After a reconnect it has to begin again.
  const onSubscribed = (event) => {
    if (source !== client || event.channel === channel) renew();
  };
  source.on("subscribed", onSubscribed);
  renew();
  return () => {
    isOver = true;
    clearTimeout(timer);
    source.off("subscribed", onSubscribed);
    // If this gets lost, the activity ends with its lifetime.
    client.rpc("activity:clear", { channel, kind }).catch(() => {});
  };
}
```

It tries again after every error. When others see nothing, call `activity:set` once as above, and the error says why.

By default, every subscriber of the channel may do this, also one without a user. `set = "users"` limits a kind to clients with a user, and `set = "nobody"` to those whose token allows it. A [token for the subscription](../authentication/#token-for-a-subscription), or the answer of your backend, can allow or forbid all kinds to a client with `"override": {"activity": {"value": true}}` or `false`. When a renewed token forbids what the client is doing, that ends at once.

## Follow what others do

The activity in the channel `board:1` is in a channel of its own, `activity:board:1`. A client subscribes to it as to any other, and first gets what is going on now. After that, each message only has what has changed:

```json
{
  "drawing": {
    "count": 2,
    "active": [{ "id": "42", "conn_info": { "name": "Ann" }, "data": { "color": "red" } }],
    "ended": ["7"]
  }
}
```

| Field | Meaning |
| --- | --- |
| `count` | How many are doing it now, all together |
| `active` | Those who have begun it, or whose data has changed. A client replaces what it knows about the same `id` |
| `ended` | The IDs of those whom a client forgets |

A kind in which nothing has changed is missing. In `active`, each has the `id` of its user, `conn_info` and `chan_info` as in the [presence](../channels/#presence), and its `data`. Without a user, `id` is that of the connection, and there is `"anonymous": true`. A client has another one after a reconnect, so put a name into `data` or into the `info` of its [token](../authentication/#anonymous-clients) if others have to recognize it.

This function keeps the whole picture, and gives it to `onChange` each time: a map with the `count` of each kind, and in `listed` those who are named, by their `id`.

```js
export function followActivity(client, channel, onChange) {
  const kinds = new Map();
  const apply = ({ data }) => {
    for (const [kind, { count, active, ended }] of Object.entries(data)) {
      const listed = kinds.get(kind)?.listed ?? new Map();
      ended.forEach((id) => listed.delete(id));
      active.forEach((one) => listed.set(one.id, one));
      kinds.set(kind, { count, listed });
    }
    onChange(kinds);
  };
  const forget = () => {
    kinds.clear();
    onChange(kinds);
  };
  const feed = client.subscribe(`activity:${channel}`);
  feed.on("subscribed", apply);
  feed.on("publication", apply);
  // Without a connection, nobody knows what goes on.
  feed.on("subscribing", forget);
  feed.on("unsubscribed", forget);
  return feed;
}
```

A client may follow a channel to which it is subscribed, and stops when that subscription ends. When it subscribes to the channel again later, call `subscribe()` of the feed again too. With a [token](../authentication/#token-for-a-subscription) for `activity:board:1`, a client can follow the channel without its messages, for example in a list of boards.

## Rules

- **Connections with the same user count once.** Somebody is typing while at least one of their devices is. Others see the data that changed last.
- **Only changes are sent.** Renewals are not, and what changes within 100 milliseconds comes in one message. So others may never see what ends right after it began.
- **Large channels stay quiet.** A message names at most `max_listed` of those who are active, 10 by default, from the one who began first. The others are only in the `count`, and move up when one of the first ends. With several nodes, the names can differ from one node to another, but not the `count`.
- **It is never stored.** Activity is not in the history. A client that comes back gets what is going on then.
- **A client also sees its own activity.** Compare the `id` to leave it out.
- **It is not a message that must arrive.** What matters later belongs in a publication.

While a namespace has kinds, all names that begin with `activity:` belong to the server, for channels and for RPC methods. Only the server publishes there.
