---
title: Status
description: Show who is online, away, or whatever else your app calls it, and when they were active last.
order: 5
---

The status of a user says whether they are there, and how. Your app names the statuses: `online,away` for people, or `ready,busy,charging` for robots. Only `offline` is that of the server, because only the server notices it.

A user is whoever has the [ID that you gave to a connection](../authentication/): a person, a device or a service. The connections of [anonymous clients](../authentication/#anonymous-clients) have no such ID, so they have no status. Leave this off if nothing identifies your clients.

## Turn it on

```sh
export SOUS_REALTIME_STATUSES="online,away"
```

The order decides three things:

- **Whoever comes online has the first status**, until the client says something else.
- **The earlier one wins** when the connections of a user differ. Somebody who is `online` on the phone and `away` on the laptop is `online`.
- **Only the first one counts as active.** The time in [`last_active`](#watch-others) is when the user had it last. With `ready,busy,charging`, that of a robot that has been `busy` for an hour is an hour ago.

So begin with the status of somebody who is there and can be reached, such as `online` or `ready`.

## Change the status

A client sets the status of its own connection with an `rpc` command, which the server answers itself (here with [`createClient`](../clients/#reusable-websocket-client), or as `{"id": 3, "rpc": {"method": "status:set", "data": {"status": "away"}}}` over any WebSocket):

```js
await client.rpc("status:set", { status: "away" });
```

For example, set `away` when nobody has touched the page for some minutes, and `online` when somebody does. After a reconnect, a client goes on with the status that it had, so others see no change. Another device begins with the status that the user has already. Still set the status in the event `connected`, whatever it is. The server may have forgotten the old one, and it cannot always tell a reconnect from another device.

## Watch others

A client subscribes to the channel `status`, with the IDs of those it wants to watch. They need not have a channel in common:

```js
// `getToken` is only for those who watch with a token, and `ids` can be missing then.
export function watchStatuses(client, ids, onChange, getToken) {
  const statuses = new Map();
  const apply = ({ data }) => {
    Object.entries(data).forEach(([id, status]) => statuses.set(id, status));
    onChange(statuses);
  };
  const subscription = client.subscribe("status", { data: { ids }, getToken });
  subscription.on("subscribed", (context) => {
    // These are all whom the client watches now.
    statuses.clear();
    apply(context);
  });
  subscription.on("publication", apply);
  return subscription;
}
```

It first gets the status of each, and then every change:

```json
{ "42": { "status": "away", "last_active": 1766650000 } }
```

`last_active` is the Unix time at which the user had the first status of the list for the last time. It is missing while they have it, and when the server does not know it.

To watch others, subscribe again with another list. One connection can watch up to [`SOUS_REALTIME_MAX_WATCHED_STATUSES`](../../reference/configuration/#statuses) users:

```js
subscription.unsubscribe();
subscription.setData({ ids: ["7", "42"] });
subscription.subscribe();
```

## Who may watch whom

Nobody may watch anybody until you say so, in one of these ways:

- **A token for the channel `status`** with the claim `ids`, a list of those whom the client may watch. It is a [token for a subscription](../authentication/#token-for-a-subscription) in every other way. A client that sends no IDs itself then gets all of them.
- **Your backend**, with `SOUS_REALTIME_WATCH_STATUSES=backend`. It gets the [question `subscribe`](../authentication/#ask-your-backend) for the channel `status`, with what the client sent in `data`, and answers with the allowed ones: `{"result": {"ids": ["7", "42"]}}`. With `expire_at` in the result, it gets the question again at that time.
- **Everybody**, with `SOUS_REALTIME_WATCH_STATUSES=users`, or `everyone` for anonymous clients too. Any ID can then be watched by whoever knows it.

Those whom a client may not watch are missing in the answer. To take somebody away later, let the token or the answer expire. If the next one has fewer of the watched IDs, the client goes on with those that are left. More IDs only count when the client subscribes again.

The server can also [choose the channel](../channels/#channels-that-the-server-chooses) `status` for a client that connects, but only together with the users: `"subs": {"status": {"ids": ["7", "42"]}}`.

## Hide somebody

Others see a hidden user as `offline`, as if they had left. This is only about the status: the user still appears with their ID in what they do in channels, such as messages, presence and activity. Your backend decides who is hidden:

- when the user connects, or when that is renewed, with `"hidden": true` in the [token](../authentication/#claims-of-a-connection) or in the answer to `connect` or `refresh`
- at any time, with [`status_update`](../../reference/api/#status_update) of the server API

It applies to all connections of the user until you say `false`. The server can [forget it](../../reference/configuration/#statuses) while the user is offline, so also put it into the token.

A client keeps its token and may connect with it long after you have changed your mind. So `false` in a token only counts when a client renews its connection with it. It always counts in `status_update` and in an answer of your backend. `true` always counts, so a client with an old token can hide the user again. To show somebody who was hidden by a token, call `status_update` and say `false` in the tokens that you give out from then on.

Hiding works at once, while somebody who leaves is `offline` only after a delay. So whoever watches at that very moment can guess what has happened. Somebody who was hidden from the start gives no such hint.

## Ask from your backend

[`status`](../../reference/api/#status) of the server API returns the status of up to 10,000 users in one request, also of those who are hidden.

## Rules

- **A reconnect is not an absence.** The status of a connection counts for another 10 seconds after it has ended. Only then the user has the status of their other devices, or is `offline`. `SOUS_REALTIME_STATUS_OFFLINE_DELAY_SECONDS` changes that.
- **Only changes are sent**, and what changes within 100 milliseconds comes in one message.
- **The server is not a database.** It remembers when somebody was active last for as long as it runs, and [not for everybody](../../reference/configuration/#statuses). Keep it in yours if it has to last. Your backend can learn from [webhooks](../webhooks/) that somebody comes or goes.

While there are statuses, the channel `status` and RPC methods that begin with `status:` belong to the server. Only the server publishes there.
