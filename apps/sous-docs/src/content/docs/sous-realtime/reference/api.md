---
title: API
description: The server API for your backend, with every method, field, error code and disconnect code.
order: 1
---

Your backend controls sous-realtime with HTTP requests. Paths, fields and codes are those of [Centrifugo](https://centrifugal.dev/docs/server/server_api), except for [`status`](#status) and [`status_update`](#status_update), so its [server SDKs](https://centrifugal.dev/docs/server/server_sdks) work too. [Compatibility](../compatibility/) lists the differences.

## Requests

Every method is a `POST` to `/api/<method>` with a JSON body and an [API key](../configuration/#api-keys):

```sh
curl https://realtime.internal/api/publish \
  -H "X-API-Key: $API_KEY" \
  -d '{"channel": "chat:room-1", "data": {"text": "hello"}}'
```

`realtime.internal` stands for an address that only your backend reaches. The [proxy for clients](../../guides/hosting/#put-a-proxy-in-front-of-it) does not pass on `/api/`.

`Authorization: apikey <key>` works too. The key belongs on your backend, never in a browser or an app.

The status is `200` when the server understood the request, whether it worked or not:

```json
{ "result": { "offset": 7, "epoch": "qFhv" } }
```

```json
{ "error": { "code": 102, "message": "unknown channel" } }
```

`400` means that the body is not valid or has more than 10,000 calls, 100,000 channels or 10,000 IDs of users, `401` that the key is missing or unknown, and `413` that the body is larger than [allowed](../configuration/#limits). These answers say what is wrong in a line of text. With the header `X-Centrifugo-Error-Mode: transport`, errors have a status of their own instead of `200`.

## Publish and read

### `publish`

Sends a message to all subscribers of a channel.

| Field | Meaning |
| --- | --- |
| `channel` | Required |
| `data` | Required. Any JSON |
| `b64data` | Base64 of data that is not JSON, instead of `data`. The [namespace](../configuration/#namespaces) must allow it |
| `idempotency_key` | A second message with the same key in the channel within 5 minutes is ignored, and gets the result of the first |
| `version` | A growing number, for channels with a history. A message whose version is not higher than the last one in the channel is ignored, which helps when messages can arrive in the wrong order |
| `version_epoch` | Names a run of versions. With another one, the numbers start again |
| `skip_history` | `true` to deliver the message without keeping it |
| `tags` | An object with text values, passed on with the message |

The result has the `offset` and `epoch` of the message, if it is kept in a history.

### `broadcast`

Publishes the same message to several `channels`, with the other fields of `publish`. The result has `responses`, one for each channel in the same order, each with a `result` or an `error`.

With Redis, the message goes to several channels at the same time, so a client in two of them may get it in another order than that of the list. After a request without an answer, some channels may have got the message and others not.

### `history`

| Field | Meaning |
| --- | --- |
| `channel` | Required |
| `limit` | The most messages to return. `-1` is all, and without it there are none, only the position |
| `since` | `{"offset": 7, "epoch": "qFhv"}` to continue after that message. The error `112` means that the epoch is another one |
| `reverse` | `true` to start with the newest |

The result has `publications`, and the `offset` and `epoch` of the channel.

### `history_remove`

Removes the messages of a `channel`. Offsets go on from where they were.

### `presence`

The result has `presence`, an object with every connection in the `channel` by its ID. Each has `user`, `client`, `conn_info` from the connection and `chan_info` from the subscription.

### `presence_stats`

The result has `num_clients` and `num_users` for a `channel`.

### `channels`

Lists the channels that have subscribers, each with `num_clients`. `pattern` such as `chat:*` chooses some of them. This looks at every channel, so do not call it for each request of a user. To learn when a channel gets subscribers or loses them, use [webhooks](../../guides/webhooks/).

### `info`

Returns `nodes`, each with `uid`, [`name`](../configuration/#server), `version`, `num_clients`, `num_users`, `num_subs`, `num_channels` and the `uptime` in seconds.

## Control connections

These methods do something to all connections of a `user`. `client`, the ID of a connection, limits them to one, and so does `session`, which clients without WebSocket get when they connect. Without a `user`, or with an empty one, they do it to **all** anonymous connections, so check the value before you send it. A user who is not connected is no error. The answer comes when all these connections know of the order, so it counts for whatever they do from then on, but they may still be connected for a moment. With several nodes, the error `100` means that [one of them may not have heard it](../../guides/hosting/#when-something-fails), or was too busy to answer within 2 seconds. The order may have been carried out all the same, but repeat it to be sure.

### `subscribe`

Subscribes the connections to a `channel`, without asking the client. It is not possible for the channel [`status`](../../guides/status/#who-may-watch-whom).

| Field | Meaning |
| --- | --- |
| `info`, `b64info` | What others in the channel see of the user |
| `data`, `b64data` | For the client, with the news about the subscription. Use it for a first message, because one that you publish right after this can come too early |
| `expire_at` | The Unix time at which the subscription ends. The whole connection then ends with `3006`, because clients cannot renew a subscription that the server has made. With `backend_renews_subscriptions` in the namespace, your backend is asked first and can give it more time |
| `recover_since` | A position as in `history`. The client also gets the messages after it, even if the namespace has `recovery = false`. If they are not all there any more, or [too many](../../guides/channels/#history-and-recovery), the client is unsubscribed right after it was subscribed, with the code `2500`, and subscribed again. It gets what comes from then on, and has to load the rest from your backend. Without a history in the channel it has no effect. Do not let one client recover much in many channels with one batch, because it can then count as too slow and be disconnected with `3008` |
| `override` | Changes options of the namespace for this subscription: `{"presence": {"value": true}}`. `presence` is the option of that name. `join_leave` is whether others learn that this client comes and goes, which they never do about a client without `presence`. `force_push_join_leave` is whether it learns that of others without asking. `force_recovery` is the option `recovery`, and `force_positioning` only tells the client when it missed something. `activity` is whether the client may [say what it does](../../guides/activity/#say-what-a-client-does) in the channel |

### `unsubscribe`

Ends the subscription to a `channel`. What you publish there after the answer does not reach the client any more, and neither does the [activity](../../guides/activity/#follow-what-others-do) that it followed with this subscription. After the end of `status`, it gets no more statuses.

### `disconnect`

Closes the connections. `disconnect` can have a `code` from 3000 to 4999 and a `reason`. `whitelist` has the IDs of connections that stay. The usual code is `3503`, after which the client does not come back by itself.

### `refresh`

Changes when the connections end: `expire_at` is a Unix time, and without it they have no end. A client that came with a token has 25 seconds more, to send a new one. `expired: true` closes them. Together with `expire_at`, `info` replaces what others see of the user.

## Statuses

These methods need [`SOUS_REALTIME_STATUSES`](../configuration/#statuses).

### `status`

Returns the [status](../../guides/status/) of up to 10,000 users, whose IDs are in the list `ids`:

```json
{
  "statuses": {
    "7": { "status": "online", "hidden": true },
    "42": { "status": "offline", "last_active": 1766650000 }
  }
}
```

It is what is true now. Those who watch a hidden user see `offline`.

### `status_update`

Decides whether others may know the status of a user. It needs `id`, and `hidden`, which is `true` or `false`. The user need not be connected.

## Calls of clients

Clients call these with the method `rpc` of their SDK. All other names go to [your backend](../../guides/authentication/#ask-your-backend).

| Method | Data | Answer |
| --- | --- | --- |
| `activity:set` | `channel`, `kind`, and optionally `data` | `lifetime_ms` and `min_interval_ms` |
| `activity:clear` | `channel` and `kind` | `{}` |
| `status:set` | `status` | `{}` |

The first two exist while a namespace has [activity](../../guides/activity/), and the last one while there are [statuses](../../guides/status/).

## Several calls at once

`batch` takes a list of calls, each an object with the name of the method:

```json
{
  "commands": [
    { "publish": { "channel": "a", "data": 1 } },
    { "presence_stats": { "channel": "b" } }
  ]
}
```

The answer has `replies` in the same order:

```json
{
  "replies": [
    { "publish": {} },
    { "presence_stats": { "num_clients": 0, "num_users": 0 } }
  ]
}
```

The calls run one after the other, or up to 8 at the same time with `"parallel": true`. When the replies together have reached [the size of a request](../configuration/#limits), the calls after that are not made and get the error `106`.

A batch without an answer may be only partly done, so send it again. A long one takes less time with `parallel`.

## Errors

Clients get the same codes as the backend. After a temporary error, the same command may work later, and SDKs repeat it.

| Code | Meaning |
| --- | --- |
| `100` | Internal error, for example because your backend, your identity provider or [Redis](../../guides/hosting/#when-something-fails) did not answer, or because a node was too busy to answer within 2 seconds. Temporary |
| `102` | The namespace of the channel is not configured |
| `103` | Not allowed, or the token with which a client subscribes is not valid. For the backend: the API key does not have this method or namespace. Temporary when a client follows the [activity](../../guides/activity/) of a channel before it is subscribed there |
| `104` | A batch has a method that does not exist, or a client calls one that begins with `activity:` or `status:` and does not exist |
| `105` | Already subscribed |
| `106` | Too many subscriptions or watched users, the data of an activity is too large, or the replies of a batch are |
| `107` | The request is not valid, for example because a field is missing |
| `108` | The namespace does not have this feature turned on, or the server does not have it. The same goes for an activity or a status that is not configured |
| `109` | The token has expired, or something that it allows has ended. SDKs get a new one |
| `110` | What your backend has allowed has already ended |
| `111` | Too many commands, or an activity was updated too soon. Temporary |
| `112` | The position in the history is not valid any more |

## Disconnects

| Code | Meaning | Comes back |
| --- | --- | --- |
| `1002` | The client broke the rules of WebSocket | yes |
| `1009` | A message was too large | no |
| `3001` | The server stops | yes |
| `3005`, `3006` | The connection or a subscription has expired | yes |
| `3008` | The client was too slow | yes |
| `3010` | Messages may be missing in a channel that the server chose, and it could not subscribe the client again, for example because Redis is gone again. Or the node was without Redis when your backend [took away access](../../guides/hosting/#when-something-fails). The client recovers if it can | yes |
| `3012` | The client did not answer a ping, or one without WebSocket has read nothing since the last one | yes |
| `3013` | Too many commands, or too many clients connected at once | yes |
| `3500` | The token with which a client connects or renews something is not valid, or a token is for another user or channel | no |
| `3501` | The client sent something that is not valid, or no token where it needs one | no |
| `3502` | The client did not send `connect` in time | no |
| `3503` | The backend closed the connection | no |
| `3504` | The user has too many connections | no |
| `3506` | A client with JSON would have to get data that is not JSON | no |
| `3508` | The client asked for something that does not exist here | no |

Your backend can choose its own from 4000 to 4999. SDKs come back after those from 4000 to 4499.

The end of a subscription has a code too. `2000` is one by the backend, or that of a feed of [activity](../../guides/activity/#follow-what-others-do) whose channel the client has left, and SDKs do not subscribe again. They do after `2500`, when messages may be missing or a client may no longer watch all of the same users, and after `2501`, when the subscription has expired, but only to channels to which the client has subscribed itself. In [those that the server chose](../../guides/channels/#channels-that-the-server-chooses), the server subscribes the client again right after `2500`, and the end of the time closes the connection with `3006`.

## Health

| Endpoint | Answer |
| --- | --- |
| `GET /health/live` | `200` while the process runs |
| `GET /health/ready` | `200` while the node can do everything, and `503` while it [cannot reach Redis](../../guides/hosting/#when-something-fails) |

Neither needs an API key.
