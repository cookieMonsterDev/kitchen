---
title: API
description: Every endpoint with its permission, request, answer, errors and limits, and the tokens with which an app registers its own devices.
order: 1
---

Requests and answers are JSON. A body needs `Content-Type: application/json`. An unknown field in a body or a query is an error, so a typing mistake does not go unnoticed. Times are RFC 3339 in UTC. The [glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/GLOSSARY.md) explains the words.

`{app}` is the name of a table in [`SOUS_PUSH_APPS`](../configuration/#apps). The IDs of users and devices are yours: any text of 1 to 255 bytes. In a path, percent-encode their special characters, such as `%2F` for `/`. The IDs of messages, campaigns and batches of events come from sous-push. They begin with `msg_`, `cmp_` and `evt_`.

| Endpoint | Permission | Purpose |
| --- | --- | --- |
| `POST /v1/apps/{app}/messages` | `messages:send` | [Send a message](#send-a-message) |
| `POST /v1/apps/{app}/messages/batch` | `messages:send` | [Send several messages](#send-several-messages) |
| `POST /v1/apps/{app}/messages/preview` | `messages:send` | [Preview a message](#preview-a-message) |
| `GET /v1/apps/{app}/messages` | `messages:read` | [List messages](#list-messages) |
| `GET /v1/apps/{app}/messages/{id}` | `messages:read` | [Read a message](#read-a-message) and its story |
| `GET /v1/apps/{app}/messages/{id}/deliveries` | `messages:read` | [Read more deliveries](#read-a-message) of a message |
| `GET /v1/apps/{app}/messages/{id}/users/{user}` | `messages:read` | [Ask why a user got nothing](#ask-why-a-user-got-nothing) |
| `POST /v1/apps/{app}/messages/{id}/cancel` | `messages:send` | [Cancel a message](#cancel-a-message) |
| `POST /v1/apps/{app}/users/{user}/devices` | `users:write` | [Register a device](#register-a-device) with an ID from sous-push |
| `PUT /v1/apps/{app}/users/{user}/devices/{device}` | `users:write` | [Register a device](#register-a-device) with your own ID |
| `DELETE /v1/apps/{app}/users/{user}/devices/{device}` | `users:write` | [Remove a device](#remove-a-device) |
| `POST /v1/apps/{app}/devices/import` | `users:write` | [Import devices](#import-devices) from Firebase |
| `GET /v1/apps/{app}/users/{user}` | `users:read` | [Read a user and their devices](#read-a-user-and-their-devices) |
| `GET /v1/apps/{app}/users/{user}/devices/{device}` | `users:read` | [Read one device](#read-a-user-and-their-devices) |
| `DELETE /v1/apps/{app}/users/{user}` | `users:erase` | [Erase a user](#erase-a-user) |
| `GET /v1/apps/{app}/users/{user}/preferences` | `users:read` | [Read category preferences](#preferences) |
| `PATCH /v1/apps/{app}/users/{user}/preferences` | `users:write` | [Update category preferences](#preferences) |
| `POST /v1/apps/{app}/topics/{topic}/subscriptions` | `users:write` | [Subscribe or unsubscribe a batch](#topics) |
| `GET /v1/apps/{app}/users/{user}/topics` | `users:read` | [List a user's topics](#topics) |
| `PUT /v1/apps/{app}/users/{user}/topics/{topic}` | `users:write` | [Subscribe a user to a topic](#topics) |
| `DELETE /v1/apps/{app}/users/{user}/topics/{topic}` | `users:write` | [Unsubscribe a user from a topic](#topics) |
| `GET /v1/apps/{app}/segments` | `content:read` | [List segments](#segments-and-audiences) |
| `PUT /v1/apps/{app}/segments/{name}` | `content:write` | [Create or update a segment](#segments-and-audiences) |
| `GET /v1/apps/{app}/segments/{name}` | `content:read` | [Read a segment](#segments-and-audiences) |
| `DELETE /v1/apps/{app}/segments/{name}` | `content:write` | [Delete a segment](#segments-and-audiences) |
| `POST /v1/apps/{app}/audiences/preview` | `content:read` | [Preview an audience](#segments-and-audiences) |
| `POST /v1/apps/{app}/campaigns` | `campaigns:write` | [Start a campaign](#start-a-campaign) |
| `POST /v1/apps/{app}/campaigns/preview` | `campaigns:read` or `campaigns:write` | [Preview a campaign](#preview-a-campaign) |
| `GET /v1/apps/{app}/campaigns` | `campaigns:read` | [List campaigns](#list-campaigns) |
| `GET /v1/apps/{app}/campaigns/{id}` | `campaigns:read` | [Read a campaign](#read-a-campaign) |
| `GET /v1/apps/{app}/campaigns/{id}/users/{user}` | `campaigns:read` | [Ask why a user got nothing in a campaign](#ask-why-a-user-got-nothing-from-a-campaign) |
| `POST /v1/apps/{app}/campaigns/{id}/{pause,resume,cancel}` | `campaigns:write` | [Pause, resume or cancel a campaign](#pause-resume-and-cancel) |
| `GET /v1/apps/{app}/templates` | `content:read` | [List templates](#templates) |
| `PUT /v1/apps/{app}/templates/{name}` | `content:write` | [Create or update a template](#templates) |
| `GET /v1/apps/{app}/templates/{name}` | `content:read` | [Read a template](#templates) |
| `DELETE /v1/apps/{app}/templates/{name}` | `content:write` | [Delete a template](#templates) |
| `POST /v1/apps/{app}/templates/{name}/preview` | `content:read` | [Preview a template](#templates) |
| `POST /v1/apps/{app}/activities` | `messages:send` | [Start a Live Activity](#live-activities) |
| `POST /v1/apps/{app}/activities/preview` | `messages:send` | [Preview starting a Live Activity](#live-activities) |
| `POST /v1/apps/{app}/activities/{name}/updates` | `messages:send` | [Update a Live Activity](#live-activities) |
| `POST /v1/apps/{app}/activities/{name}/updates/preview` | `messages:send` | [Preview updating a Live Activity](#live-activities) |
| `POST /v1/apps/{app}/activities/{name}/end` | `messages:send` | [End a Live Activity](#live-activities) |
| `POST /v1/apps/{app}/activities/{name}/end/preview` | `messages:send` | [Preview ending a Live Activity](#live-activities) |
| `GET /v1/apps/{app}/activity-channels` | `content:read` | [List Live Activity broadcast channels](#live-activities) |
| `POST /v1/apps/{app}/activity-channels` | `content:write` | [Create a Live Activity broadcast channel](#live-activities) |
| `DELETE /v1/apps/{app}/activity-channels/{name}` | `content:write` | [Delete a Live Activity broadcast channel](#live-activities) |
| `PUT /v1/apps/{app}/users/{user}/status` | `users:write` | [Say whether a user is online](#user-status) |
| `POST /v1/apps/{app}/user-status-events` | signature | [Take the events of sous-realtime](#user-status) |
| `POST /v1/apps/{app}/users/{user}/read` | `users:write` | [Report what a user has read](#read-and-clear) |
| `POST /v1/apps/{app}/huawei-receipts` | HMAC signature | [Receive HarmonyOS delivery receipts](#huawei-receipts) |
| `GET /v1/apps/{app}/providers` | `providers:read` | [Look at the providers](#look-at-the-providers) |
| `GET /v1/event-batches` | `events:read` | [List events that were not delivered](#send-events-again) |
| `POST /v1/event-batches/{id}/redeliver` | `events:write` | [Send events again](#send-events-again) |
| `POST /v1/client/devices` | [client token](#client-tokens) | [Register a device](#register-a-device-from-the-app) from the app |
| `PUT /v1/client/devices/{device}` | [client token](#client-tokens) | The same with your own ID |
| `DELETE /v1/client/devices/{device}` | [client token](#client-tokens) | [Remove a device](#register-a-device-from-the-app) from the app |
| `POST /v1/client/devices/{device}/confirm` | [client token](#client-tokens) | [Confirm a UnifiedPush device endpoint](#confirm-a-device) |
| `PUT /v1/client/devices/{device}/activity-start-tokens/{kind}` | [client token](#client-tokens) | [Store a Live Activity push-to-start token](#live-activities) |
| `PUT /v1/client/devices/{device}/activities/{name}` | [client token](#client-tokens) | [Store a Live Activity update token](#live-activities) |
| `DELETE /v1/client/devices/{device}/activities/{name}` | [client token](#client-tokens) | [Delete a Live Activity update token](#live-activities) |
| `PUT /v1/client/topics/{topic}` | [client token](#client-tokens) (`topics`) | [Subscribe to a topic](#topics) from the app |
| `DELETE /v1/client/topics/{topic}` | [client token](#client-tokens) (`topics`) | [Unsubscribe from a topic](#topics) from the app |
| `GET /v1/client/preferences` | [client token](#client-tokens) (`preferences`) | [Read category preferences](#preferences) from the app |
| `PATCH /v1/client/preferences` | [client token](#client-tokens) (`preferences`) | [Update category preferences](#preferences) from the app |
| `POST /v1/client/read` | [client token](#client-tokens) (`read`) | [Report what the user has read](#read-and-clear) from the app |
| `POST /v1/client/track` | tracking token | [Report delivery and open events](#tracking) |
| `GET /v1/client/socket` | [client token](#client-tokens) (`socket`) | [Open a direct WebSocket connection](#direct-connection) |
| `GET /health/live`, `GET /health/ready` | none | [Check the health](#check-the-health) |

A server speaks HTTP/1.1.

## Authentication

Your backend sends an [API key](../configuration/#api-keys) with every request:

```sh
curl https://push.example.com/v1/apps/shop/providers \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY"
```

An unknown key gets `401 unauthorized`. The key must also be allowed to use the app and must have the permission of the endpoint. If the app is missing, the answer is `404 unknown_app`, whether the app exists or not. If the permission is missing, it is `403 forbidden` with its name.

Never put an API key into an app or a web page. Use [client tokens](#client-tokens) there.

## Send a message

```sh
curl https://push.example.com/v1/apps/shop/messages \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --header "Idempotency-Key: order-8812-shipped" \
  --json '{
    "to": { "user": "ann" },
    "title": "Order shipped",
    "text": "It arrives on Tuesday.",
    "data": { "order": "8812" },
    "link": "https://shop.example.com/orders/8812",
    "category": "orders",
    "replace_key": "order-8812"
  }'
```

| Field | Rule |
| --- | --- |
| `to` | Required. Exactly one of the four [forms](#recipients) below |
| `title` | Optional. The first line |
| `subtitle` | Optional. A line below the title. Only Apple has one. Elsewhere it becomes a part of the text |
| `text` | Optional. The text. A non-silent message without a `template` needs a `title`, a `subtitle` or a `text` that is not empty |
| `template` | Optional. `{ "name", "variables"? }` of a stored [template](#templates) when `[<app>.templates]` is configured; cannot be combined with `title`, `subtitle`, `text`, or `silent: true` |
| `image` | Optional. Complete `https://` URL (at most 2,000 bytes, no credentials) of an image attachment. Mapped per platform; see [Rich notifications](../../guides/rich-notifications/) |
| `actions` | Optional. Up to 3 interactive action buttons `{ "id", "title", "link"? }` with unique `id` (1 to 64 bytes), `title` (1 to 128 bytes) and optional complete URL `link` (at most 2,000 bytes). See [Rich notifications](../../guides/rich-notifications/) |
| `sound` | Optional. Sound name (1 to 128 bytes, e.g. `default` or `chime.caf`). Omitted on Web Push. See [Rich notifications](../../guides/rich-notifications/) |
| `badge` | Optional. Non-negative 32-bit integer icon badge (`0` clears the badge on iOS). Omitted on Web Push. See [Rich notifications](../../guides/rich-notifications/) |
| `silent` | Optional. `true` for a background/silent update (`data`-only on FCM, `background` with priority 5 on APNs, skipped as `not_supported` on Web Push). Cannot be combined with `title`, `subtitle`, `text`, `template`, `image`, `actions`, `sound`, or `badge`. See [Rich notifications](../../guides/rich-notifications/) |
| `group` | Optional. Group key (1 to 128 bytes, no U+0000) when [`[<app>.grouping]`](../configuration/#grouping-appgrouping) is enabled (`409 feature_off` when off). Cannot be combined with `replace_key` or `silent: true`, and is not supported on campaigns (`422`). See [Frequency limits and grouping](../../guides/limits-and-grouping/) |
| `send_at` | Optional. RFC 3339 timestamp with UTC offset, at most 365 days ahead. Cannot be combined with `send_at_local`. `expires_in` counts from `send_at`. See [Scheduling](../../guides/scheduling/) |
| `send_at_local` | Optional. Wall-clock local date and time without offset (`YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS`), at most 365 days ahead. Uses the user's time zone (falling back to `apps.<app>.time_zone`, then UTC) with `Disambiguation::Compatible`. See [Scheduling](../../guides/scheduling/) |
| `only_when_needed` | Optional. `true` waits a moment, and sends only if the user is not online then. Needs [`[<app>.only_when_needed]`](../configuration/#only-when-needed-apponly_when_needed) (`409 feature_off`), and a message that lives longer than the wait. Not in campaigns (`422`). See [Only when needed](../../guides/only-when-needed/) |
| `fallback_after` | Optional. 60 to 86400 seconds in which the user can open the message before the event `message.fallback` is sent. Needs [`[<app>.fallback]`](../configuration/#fallback-appfallback) (`409 feature_off`). Not in campaigns (`422`). See [Fallback](../../guides/fallback/) |
| `sealed` | Optional. Map of up to 1,000 device IDs to opaque backend-encrypted strings (1 to 8,192 bytes each) when [`[<app>.encryption]`](../configuration/#encryption-appencryption) is enabled (`409 feature_off` when off). Passed through untouched in `sous_push.sealed`; cannot be combined with plaintext fields, `group`, or campaigns (`422`). See [Payload encryption](../../guides/encryption/) |
| `data` | Optional. An object with at most 100 texts for your app. The names `aps`, `from`, `message_type`, `gcm` and `sous_push`, and those that begin with `google` or `gcm.`, are reserved |
| `link` | Optional. A complete URL of at most 2,000 bytes that opens after a click. Required when the app has Web Push without a [`default_link`](../configuration/#web-push) |
| `category` | Optional. The kind of the message, such as `orders`, 1 to 64 bytes. It must be in the [configuration](../configuration/#categories) if the app lists categories |
| `urgency` | Optional. `low`, `normal` or `urgent`. The default is `normal` |
| `replace_key` | Optional. 1 to 255 bytes. A newer message with the same key replaces the older notification |
| `expires_in` | Optional. For how many seconds sous-push and the provider may still try to deliver it, 0 to 2419200, which is 28 days. The default is the [`default_expiry`](../configuration/#apps) of the app. With `0` there is one try |

[Sending](../../guides/sending/) explains the fields with examples, and what each provider does with them.

The answer comes when the message is stored:

```json
{ "id": "msg_01a2c2ef59da75a28fe1f852a9a8f400" }
```

The status is `202`. From then on the message is not lost when a node crashes. It does not say that a provider has the message, and a `202` also comes for a user without a device. [Read the message](#read-a-message) or wait for an [event](../../guides/webhooks/) to know what happened.

The size is checked before the answer, for each provider of the app, also when the user has no device there. A message that is too large for one of them gets `422 payload_too_large`:

| Provider | Limit |
| --- | --- |
| Apple | 4,096 bytes for the whole payload (5,120 bytes for Live Activity broadcast channels) |
| Firebase | 4,096 bytes for the texts and `data`, names and values together. The payload that Firebase passes to an Apple device must also fit into 4,096 bytes |
| Web Push, UnifiedPush and KaiOS | 3,993 bytes, because the encryption needs the rest of 4,096 |
| Huawei HMS and HarmonyOS Next | 4,096 bytes |
| Ubuntu Touch | 2,048 bytes for `data` |
| Windows (WNS) | 5,000 bytes for the toast XML or raw body |
| Direct WebSocket | 4,096 bytes |

sous-push adds some fields of its own, such as the ID of the message, so there is a little less room for your texts. When [`[<app>.encryption]`](../configuration/#encryption-appencryption) is enabled, size checks also include the 103-byte RFC 8291 overhead, base64url expansion, and neutral outer wrapper. A [preview](#preview-a-message) shows the exact size.

### Recipients

| Form | Sends to |
| --- | --- |
| `{ "user": "ann" }` | All devices of the user |
| `{ "users": ["ann", "bob"] }` | All devices of 1 to 1,000 users |
| `{ "device": { "user": "ann", "device": "ann-phone" } }` | One device |
| `{ "devices": [{ "user": "ann", "device": "ann-phone" }] }` | 1 to 1,000 devices |

Someone who is named twice gets the message once. Unknown users do not cause an error. The message has a failed delivery with the reason `no_device` for each of them.

### Repeat a request safely

After a timeout or a `503`, your backend cannot know whether the message was stored. Send an `Idempotency-Key`, and repeat the same request with the same key: the message is sent only once.

- The key has 1 to 255 visible ASCII characters, and is valid for 24 hours in its app.
- A repeated request gets `200` instead of `202`, with the `id` of the first one.
- The same key with another body or for another endpoint gets `409 idempotency_conflict`. The body is compared byte by byte, so send the same text again, and do not build the JSON again in another order.
- A repeated request counts against the [`requests_per_second`](#limits) of the API key again. When another limit is reached, it still gets its `200`.

Use something that names the reason for the message, such as `order-8812-shipped`, and not a random value that a restart of your backend loses.

### Traces

With a [`traceparent`](https://www.w3.org/TR/trace-context/) header, the request belongs to your trace. The [events](../../guides/webhooks/#events) about the message name this trace if it is sampled. See [Telemetry](../../guides/telemetry/#traces).

## Send several messages

```sh
curl https://push.example.com/v1/apps/shop/messages/batch \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "messages": [
      { "to": { "user": "ann" }, "text": "Your table is ready." },
      { "to": { "user": "bob" }, "text": "Your table is ready in 10 minutes." }
    ]
  }'
```

`messages` has 1 to 1,000 messages with the same fields as [one message](#send-a-message). Together they have at most 10,000 recipients. The answer has the IDs in the same order:

```json
{ "messages": [{ "id": "msg_01a2c2ef85f776298a144ca5e09740c0" }, { "id": "msg_01a2c2ef85f776298a144ca5e09740c1" }] }
```

All messages are accepted or none. An error names the message that caused it, counted from 0: `messages[1]: category is not in …`. One `Idempotency-Key` covers the whole request.

To send the same content to many users, use one message with `users` and not a batch: it needs less work.

## Preview a message

`POST /v1/apps/{app}/messages/preview` takes the body of [one message](#send-a-message) and answers what would happen now. It sends and stores nothing, and does not count as sent messages. This example has the message from above to `{ "users": ["ann", "bob"] }`:

```json
{
  "devices": [
    { "user": "ann", "device": "ann-phone", "provider": "apns", "verdict": "send", "at": "now", "payload": 0 },
    {
      "user": "bob",
      "device": null,
      "provider": null,
      "verdict": "fail",
      "reason": {
        "code": "no_device",
        "sentence": "The user has no device.",
        "remedy": "Register a device of the user first."
      }
    }
  ],
  "more": 0,
  "counts": { "send": 1, "wait": 0, "fail": 1, "expire": 0, "reasons": { "no_device": 1 } },
  "payloads": [
    {
      "provider": "apns",
      "size": 264,
      "limit": 4096,
      "headers": { "apns-topic": "com.example.shop", "apns-priority": "10", "…": "…" },
      "body": { "aps": { "alert": { "title": "Order shipped", "body": "It arrives on Tuesday." }, "…": "…" }, "…": "…" }
    }
  ],
  "assumptions": [{ "code": "provider_decides", "sentence": "The provider can still refuse a message." }]
}
```

- **`devices`** has the first 100 devices, and one entry for a user without a device. `more` is the number of the others. `at` is `now` or the time when a wait ends. With [`messages_per_minute`](../configuration/#firebase), that time is an estimate from the messages in front. `reason` is there for all but `send`. See [Reasons](../reasons/).
- **`counts`** has all devices, by their `verdict` and by the reason.
- **`payloads`** has each different payload once, as the provider would get it. The number in `payload` is its position. Addresses and keys are left out. The ID of the message is an example, and the time until it expires counts from now. The content for Web Push is shown before its encryption.
- **`assumptions`** says what sous-push cannot know in advance.

| Verdict | Meaning |
| --- | --- |
| `send` | It would go to the provider now |
| `wait` | It would wait until the time in `at` |
| `fail` | It would not be sent |
| `expire` | The message would be too late |

| Assumption | Meaning |
| --- | --- |
| `provider_decides` | The provider can still refuse a message, for example because the app was deleted from the phone |
| `target_state_of_this_node` | A provider is paused or slow on the node that answered, other messages are in front, or the message has too many devices to send all at once. It may wait, or wait for another time than shown. Other nodes may see it differently |

An error in the body gets the same answer as if you sent it.

## Read a message

```sh
curl https://push.example.com/v1/apps/shop/messages/msg_01a2c2eff7db77008f9e7c620a99d9da \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY"
```

```json
{
  "id": "msg_01a2c2eff7db77008f9e7c620a99d9da",
  "app": "shop",
  "status": "waiting",
  "urgency": "normal",
  "category": "orders",
  "created_at": "2026-12-29T17:53:56.187Z",
  "finished_at": null,
  "recipients": 1,
  "accepted": 0,
  "failed": 0,
  "stopped": 0,
  "story": [{ "at": "2026-12-29T17:53:56.187Z", "step": "queued" }],
  "deliveries": [
    {
      "user": "ann",
      "device": "ann-phone",
      "provider": "apns",
      "status": "waiting",
      "reason": {
        "code": "provider_unavailable",
        "sentence": "The provider answered that it cannot take messages now.",
        "remedy": "Nothing. Use another way for messages that cannot wait."
      },
      "tries": 1,
      "story": [
        { "at": "2026-12-29T17:53:56.189Z", "step": "sent" },
        {
          "at": "2026-12-29T17:53:56.19Z",
          "step": "waiting",
          "until": "2026-12-29T18:10:21.402Z",
          "reason": {
            "code": "provider_unavailable",
            "sentence": "The provider answered that it cannot take messages now.",
            "remedy": "Nothing. Use another way for messages that cannot wait.",
            "answer": "ServiceUnavailable"
          }
        }
      ]
    }
  ],
  "next_deliveries": null
}
```

- `recipients` is the number of users or devices that the message names. `accepted`, `failed` and `stopped` count the deliveries that ended: one for each device, and one for a user without a device. So `accepted` can be larger than `recipients`: a message to one user with three devices has 1 recipient and up to 3 accepted deliveries.
- `reason` is there when all deliveries that led to the status have the same one.
- `deliveries` has the first 100 of those that ended or wait. One that is being sent at this moment is missing. `device` and `provider` are `null` for a user without a device, and only `provider` for a device without an address, such as one that was removed. Each delivery may include `delivered_at`, `opened_at` and `read_at` when known.
- `next_deliveries` is `null`, or the `cursor` for the next page: `GET /v1/apps/{app}/messages/{id}/deliveries?cursor=…&limit=100`. It answers `{ "deliveries": […], "next_cursor": … }`, with `"tracking": "unknown"` when [tracking](../configuration/#tracking-apptracking) is off.
- The title, text and data are not in the answer. They are deleted when the message is finished.

| Status | Meaning |
| --- | --- |
| `queued` | Accepted. No device was tried yet |
| `sending` | Devices are being tried |
| `waiting` | A delivery waits. Its `story` says until when and why |
| `accepted` | The provider took it for at least one device. That does not say that the device showed it |
| `failed` | No provider took it, and at least one delivery failed |
| `cancelled` | You [cancelled](#cancel-a-message) it, or [erased](#erase-a-user) its user |
| `expired` | It could not be sent in time |
| `replaced` | A newer message with the same `replace_key` came before a provider took it |
| `skipped` | No provider took it and nothing failed, but its deliveries stopped in different ways: one was replaced and another cancelled, for example |

The last six are final. A delivery is `waiting`, `accepted`, `failed`, `cancelled`, `expired` or `replaced`.

### Stories

The `story` tells what happened, in order. `at` is the time and `step` is one of `queued`, `waiting`, `sent`, `retried`, `accepted`, `failed`, `cancelled`, `expired`, `replaced`, `delivered`, `opened` and `read`. Every wait and every end other than `accepted` has a [`reason`](../reasons/). `until` is when a wait ends, and `try` the number of a repeated try.

A story has at most 40 entries. When there are more, those in the middle are replaced by one entry `{ "omitted": 12 }`.

Messages are kept for [30 days](../configuration/#retention) after their end. Then they answer `404 not_found`.

## List messages

`GET /v1/apps/{app}/messages` lists the newest first, without stories and deliveries:

| Query | Rule |
| --- | --- |
| `status` | Optional. One of the [statuses](#read-a-message) |
| `category` | Optional |
| `user` | Optional. Messages that name this user or one of their devices |
| `from`, `to` | Optional. Messages accepted from the first time on, and before the second, such as `2026-12-29T00:00:00Z` |
| `limit` | Optional. 1 to 100, the default is 50 |
| `cursor` | Optional. The `next_cursor` of the page before |

```json
{
  "messages": [
    {
      "id": "msg_01a2c2ef811e76248f25069f99592593",
      "app": "shop",
      "status": "failed",
      "reason": {
        "code": "no_device",
        "sentence": "The user has no device.",
        "remedy": "Register a device of the user first."
      },
      "urgency": "normal",
      "category": null,
      "created_at": "2026-12-29T17:53:25.79Z",
      "finished_at": "2026-12-29T17:53:25.792Z",
      "recipients": 1,
      "accepted": 0,
      "failed": 1,
      "stopped": 0
    }
  ],
  "next_cursor": null
}
```

Go on until `next_cursor` is `null`. One request looks at a limited number of messages, so with a filter a page can have fewer than `limit`, or none, and still a `next_cursor`. Set `from` and `to` when you look for one user among many messages.

## Ask why a user got nothing

`GET /v1/apps/{app}/messages/{id}/users/{user}` tells what a message did for one user. This is the question of your support: "Why did Ann not get the message?"

```json
{
  "message": "msg_01a2c2ef811e76248f25069f99592593",
  "user": "bob",
  "certainty": "recorded",
  "status": "failed",
  "reason": {
    "code": "no_device",
    "sentence": "The user has no device.",
    "remedy": "Register a device of the user first."
  },
  "story": [{ "at": "2026-12-29T17:53:25.79Z", "step": "queued" }],
  "deliveries": [
    {
      "user": "bob",
      "device": null,
      "provider": null,
      "status": "failed",
      "reason": { "code": "no_device", "sentence": "The user has no device.", "remedy": "Register a device of the user first." },
      "tries": 0,
      "story": [{ "at": "2026-12-29T17:53:25.791Z", "step": "failed", "reason": { "code": "no_device", "…": "…" } }]
    }
  ]
}
```

- **`deliveries`** has those of the user, as in [the message](#read-a-message).
- **`status` and `reason`** are those of the device for which it went best. When one device got the message, `status` is `accepted`, although another one failed.
- **`certainty`** is `recorded` when the answer is from the records, and `unknown` with the reason `records_deleted` when the ID is from a time whose records are deleted. A younger ID that does not exist gets `404 not_found`.
- **A user that the message does not name** gets the reason `not_a_recipient`, with `status` `null`. An [erased](#erase-a-user) user gets the same answer.

`accepted` is all that sous-push can know. If the user saw nothing after that, look at the settings of the device. [Stories and preview](../../guides/stories-and-preview/) has more examples.

## Cancel a message

`POST /v1/apps/{app}/messages/{id}/cancel` has no body. It stops what waits, and cannot take back what a provider has:

```json
{ "id": "msg_01a2c2eff7db77008f9e7c620a99d9da", "status": "cancelled", "cancelled": 1, "not_cancelled": 0 }
```

`cancelled` counts the devices, or the users whose devices were not looked up yet, that do not get the message any more. `not_cancelled` counts the others. When nothing could be cancelled, the answer is `409`: `already_sending` while the message is being sent, and `already_finished` after its end. Most messages are sent within a moment, so this is for messages that wait.

## Register a device

Your backend can register a device, or [the app itself](#register-a-device-from-the-app) with a client token. Do it at every start of the app, because providers change addresses. The guide on [devices](../../guides/devices/) explains when and why.

```sh
curl --request PUT https://push.example.com/v1/apps/shop/users/ann/devices/ann-phone \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "platform": "ios",
    "address": { "apns": { "token": "<hexadecimal digits>", "environment": "production" } },
    "language": "de-CH",
    "time_zone": "Europe/Zurich",
    "app_version": "4.2.0",
    "attributes": { "plan": "pro" }
  }'
```

| Field | Rule |
| --- | --- |
| `platform` | Required. `ios`, `macos`, `android`, `web`, `harmonyos`, `kaios`, `ubuntu_touch`, `linux` or `windows` |
| `address` | Required. Exactly one of the [addresses](#addresses) below |
| `language` | Optional. A language tag such as `de-CH`, at most 35 bytes |
| `time_zone` | Optional. An IANA name such as `Europe/Zurich` |
| `app_version` | Optional. 1 to 64 bytes |
| `attributes` | Optional. An object with at most 50 texts, numbers and booleans of your own. A name has 1 to 64 characters, a text at most 256 |
| `encryption` | Optional. Device P-256 uncompressed public key (`p256dh`) and 16-byte random secret (`auth`), both unpadded base64url, for [server-encrypted payloads](../../guides/encryption/). Requires [`[<app>.encryption]`](../configuration/#encryption-appencryption) (`409 feature_off` when off) |
| `replaces` | Optional. The old address of this installation, if the app knows that it changed. The device that has it is removed |

A registration replaces everything that was known of the device. A field that you leave out is empty after that, so send all of them each time. `language` selects [template](#templates) languages, `time_zone` drives local-time scheduling and quiet hours, and `app_version` and `attributes` can be matched in [segments](#segments-and-audiences).

The answer is `201` for a new device and `200` for a known one:

```json
{
  "id": "ann-phone",
  "user": "ann",
  "platform": "ios",
  "provider": "apns",
  "registered_at": "2026-12-29T17:53:15.665Z",
  "removed": null
}
```

`POST /v1/apps/{app}/users/{user}/devices` does the same without your own ID. The answer has a new one, which begins with `dev_`. The app has to keep it and use `PUT` from then on.

- **An address belongs to one device.** If another device or user registers it, the first one loses it, with the reason `registered_elsewhere`. So after a change of account on a phone, the new user gets the messages and the old one does not.
- **A user has at most 100 devices.** One more removes the one that registered longest ago, with the reason `too_many_devices`.
- **The address is never in an answer,** because it is enough to send messages in some cases.

### Addresses

| `address` | Rule |
| --- | --- |
| `{ "apns": { "token", "environment" } }` | For `ios` and `macos`. `token` has hexadecimal digits. `environment` is `production` or `sandbox`, and has no default, because a token works only in its own one |
| `{ "fcm": { "token" } }` or `{ "fcm": { "fid" } }` | A registration token or a Firebase installation ID, at most 4,096 bytes |
| `{ "web_push": { "endpoint", "keys", "vapid_key", "encoding" } }` | For `web`, `kaios` and UnifiedPush. The result of `subscription.toJSON()` in the browser, whose `expirationTime` is allowed too. `vapid_key` is the public key with which the browser subscribed (required with [several keys](../configuration/#web-push)). `encoding` is `aes128gcm` (default) or `aesgcm` |
| `{ "hms": { "token" } }` | For Huawei HMS on `android` |
| `{ "harmonyos": { "token" } }` | For Huawei Push Kit on `harmonyos` |
| `{ "ubuntu_touch": { "token" } }` | For UBports on `ubuntu_touch` |
| `{ "wns": { "channel" } }` | For Windows Notification Services (`*.notify.windows.com`) on `windows` |
| `{ "socket": {} }` | For [direct WebSocket delivery](#direct-connection) when `[<app>.direct]` is enabled |

An address of a provider that the app does not have gets `409 feature_off`. An endpoint must have `https` and at most 1,000 bytes, and must not be in a [private network](../configuration/#private-addresses).

### Register a device from the app

With a [client token](#client-tokens), the app does this without your backend. The user is in the token, so the path has none:

```js
const response = await fetch("https://push.example.com/v1/client/devices/" + deviceId, {
  method: "PUT",
  headers: { authorization: `Bearer ${clientToken}`, "content-type": "application/json" },
  body: JSON.stringify({ platform: "web", address: { web_push: subscription.toJSON() } }),
});
```

`POST`, `PUT` and `DELETE` take the same bodies and give the same answers as above. A web page can do this only when its origin is in the [`client_origins`](../configuration/#apps) of the app. The app cannot read devices or messages, or send any.

## Read a user and their devices

`GET /v1/apps/{app}/users/{user}` answers `{ "user": "ann", "devices": […] }`, and an empty list for an unknown user. `GET /v1/apps/{app}/users/{user}/devices/{device}` answers one device, or `404`:

```json
{
  "id": "ann-phone",
  "user": "ann",
  "platform": "ios",
  "provider": "apns",
  "registered_at": "2026-12-29T17:53:15.675Z",
  "removed": {
    "at": "2026-12-29T17:54:07.143Z",
    "reason": {
      "code": "device_gone",
      "sentence": "The provider says that this address no longer exists, so the device was removed.",
      "remedy": "Nothing. The app registers again when it is opened."
    }
  },
  "created_at": "2026-12-29T17:53:15.665Z",
  "language": "de-CH",
  "time_zone": "Europe/Zurich",
  "app_version": "4.2.0",
  "attributes": { "plan": "pro" }
}
```

`removed` is `null` for a device that gets messages. A removed device stays in the list until the end of the [retention](../configuration/#retention), so that you can see what happened to it. `created_at` is the first registration and `registered_at` the last one.

## Remove a device

`DELETE /v1/apps/{app}/users/{user}/devices/{device}` answers `204`, or `404` when the user has no such device or it is removed already. Do this when a user signs out: otherwise the phone still shows messages of the old account. The device keeps its ID and gets the reason `unregistered`. A later registration brings it back.

## Erase a user

`DELETE /v1/apps/{app}/users/{user}` deletes everything about a user, for example after a request under the GDPR:

- **At once:** all devices with their addresses and attributes. The user gets no more messages.
- **Later:** the user in the records of messages and in events that were not sent yet. sous-push reads all records for this, at most once in 24 hours, so it can take a day and longer. What it [cannot read](../../guides/hosting/#records-that-a-node-cannot-read) may name the user too, so it ends such messages of the app and deletes such events. Then it sends the event [`user.erased`](../../guides/webhooks/#events).

The answer is `202 { "status": "erasing" }`, also for an unknown user. Copies in your backups and in the logs of your webhook are your own task, and so is what Apple, Google and the browsers' push services store.

Stop signing [client tokens](#client-tokens) for the user first. A device that registers before the event is deleted with it. A token that is still valid can register a device again after the event, so keep tokens short.

Wait for the event before you use the same ID again, and register the devices of a user who comes back only after it. Until then, new devices of the user are deleted too, and new messages to the user can lose their records or end with the reason `user_erased`.

## Look at the providers

`GET /v1/apps/{app}/providers` shows the state of the connections, and [alerts](../reasons/#reasons-for-an-alert) about problems that a person has to solve:

```json
{
  "providers": [
    {
      "provider": "fcm",
      "scope": null,
      "status": "paused",
      "until": "2026-12-29T17:57:18.547Z",
      "reason": {
        "code": "provider_throttled",
        "sentence": "The provider asked to send more slowly for the whole app.",
        "remedy": "Send to large audiences more slowly, or ask the provider for a higher quota."
      },
      "connections": 1,
      "in_flight": 0,
      "queued": 0,
      "limits": { "max_connections": 16, "messages_per_minute": 600000 },
      "alerts": []
    }
  ]
}
```

- `scope` is `production` or `sandbox` for `apns`, and the origin of the push service for `web_push`.
- `status` is `working`, `paused` until the time in `until`, or `unused` when the node has not used it yet.
- `in_flight` has the requests without an answer, and `queued` the messages that wait in memory for a connection.
- `alerts` has entries `{ "reason", "since", "last_at", "count" }`.

The connections are those of the node that answers. The alerts are the same on all nodes.

## Send events again

A batch of events that your [webhook](../../guides/webhooks/) did not take is tried for [about 3 days](../../guides/webhooks/#retries), and then given up. `GET /v1/event-batches` lists the batches that are not delivered yet. `status` can be `waiting`, `sending` or `failed`, and `limit` and `cursor` work as for [messages](#list-messages):

```json
{
  "event_batches": [
    {
      "id": "evt_01a2c2f022a773149e024342e89e9fa4",
      "webhook": "main",
      "status": "waiting",
      "created_at": "2026-12-29T17:54:07.143Z",
      "due_at": "2026-12-29T17:54:12.761Z",
      "tries": 1,
      "events": 1,
      "last_error": "cannot connect"
    }
  ],
  "next_cursor": null
}
```

`POST /v1/event-batches/{id}/redeliver` tries a batch again at once, and gives it all its tries again. It answers `202` with the batch. A delivered batch is deleted, so it answers `404`.

`status` in the answer is `waiting`, `sending` or `failed`. `last_error` is `status 500` or another status, `timeout`, `cannot connect`, `cannot resolve the host` or `the connection failed`.
When several apps share a webhook, a batch can have events of all of them. So a key works only with the batches of a webhook if it may use every app that names this webhook. Other batches are missing in the list, and `redeliver` answers `404` for them.

## Check the health

| Endpoint | `200` | `503` |
| --- | --- | --- |
| `GET /health/live` | The process runs | |
| `GET /health/ready` | The node can read its database and store messages there | It cannot, or its clock [differs](../../guides/hosting/#keep-the-clocks-in-sync) from that of PostgreSQL |

The `message` of a `503` says what is wrong. After the database refused a message because its disk is full, the answer is `503` for 30 seconds, unless a message is stored before. So a load balancer sends some requests again from time to time, which find out whether there is room.

Both need no key. A provider or a webhook that does not work changes neither, because the node still accepts messages.

## Client tokens

A client token lets an app or a web page register its own device. It is a JWT that your backend signs for a user who is signed in. sous-push is not involved in making it:

```js
import { createHmac } from "node:crypto";

const encode = (value) => Buffer.from(JSON.stringify(value)).toString("base64url");

export function clientToken(user, secret) {
  const now = Math.floor(Date.now() / 1000);
  const claims = { aud: "sous-push/shop", sub: user, iat: now, exp: now + 600 };
  const content = `${encode({ alg: "HS256", typ: "JWT" })}.${encode(claims)}`;
  return `${content}.${createHmac("sha256", secret).update(content).digest("base64url")}`;
}
```

Every library for JWT can do the same. `secret` is one of the [`client_secrets`](../configuration/#apps) of the app, used as text. If the service that signs the tokens should not share a secret with sous-push, sign with ES256 and put the public key into `client_public_keys`.

| Claim | Rule |
| --- | --- |
| `aud` | Required. `sous-push/` and the name of the app |
| `sub` | Required. The ID of the user |
| `iat`, `exp` | Required. When the token was made and when it ends, at most 24 hours later. Minutes are enough |
| `nbf` | Optional. When it begins to be valid |
| `device` | Optional. The ID of the only device that the token may register or remove. When it [reports what was read](#read-and-clear), this device gets no silent update |
| `can` | Optional. A list of scopes from `devices`, `topics`, `preferences`, `read`, `socket`. Without it, the token has `devices` |

The clocks of the two servers may differ by 30 seconds. A token that is not valid gets `401 unauthorized`, with the claim to look at. Of the endpoints for devices, a token with `device` can only use `PUT` and `DELETE` for this device, and gets `403 forbidden` from the rest.

One user can make 60 requests in a minute. To change a secret, add the new one to the list, sign with it, and remove the old one when its last token has ended.

## Errors

```json
{ "error": { "code": "invalid_request", "message": "urgency must be one of `low`, `normal`, `urgent`" } }
```

Decide by `code`; the text of `message` may change. It names the field, but never quotes what you sent.

| Status | `code` | Meaning | Send again? |
| --- | --- | --- | --- |
| `400` | `malformed_json` | The body is not JSON | no |
| `400` | `invalid_cursor` | The `cursor` is not from this list | no |
| `401` | `unauthorized` | The API key or the client token is missing or not valid | with a valid one |
| `403` | `forbidden` | The API key or token does not have the permission | no |
| `404` | `unknown_app` | The API key has no such app | no |
| `404` | `not_found` | There is no such message, device, batch or path | no |
| `405` | `method_not_allowed` | The path does not have this method | no |
| `409` | `feature_off` | The app has not enabled this provider or optional feature | after a change of the configuration |
| `409` | `channel_exists` | A Live Activity broadcast channel with this name already exists | no |
| `409` | `credentials_refused` | Google does not let the service account [read topics](#import-devices) | after a change of its roles |
| `409` | `idempotency_conflict` | The `Idempotency-Key` was used for another request | with another key |
| `409` | `already_sending` | Nothing could be [cancelled](#cancel-a-message), because it is being sent | no |
| `409` | `already_finished` | The message is finished, so nothing can be cancelled | no |
| `413` | `body_too_large` | The body has more bytes than the endpoint takes | no |
| `415` | `unsupported_media_type` | The body needs `Content-Type: application/json` | no |
| `422` | `invalid_request` | A field is missing, unknown or wrong, or the request has more messages for one user than [`messages_per_user_per_minute`](#limits) | no |
| `422` | `unknown_category` | The app lists its [categories](../configuration/#categories), and this is none of them | no |
| `422` | `missing_variable` | A required template variable is missing | no |
| `422` | `too_many_recipients` | More than 1,000 recipients in a message, or 10,000 in a request | in smaller parts |
| `422` | `payload_too_large` | The message is too large for a provider of the app | no |
| `429` | `rate_limited` | Too many requests or recipients for this API key or user | after `Retry-After` |
| `429` | `user_rate_limited` | Too many messages for one user or several. None of the request was accepted | after `Retry-After` |
| `503` | `unavailable` | The database or the node cannot take the request now, or Firebase does not answer an [import](#import-devices) | after `Retry-After`, with the same [`Idempotency-Key`](#repeat-a-request-safely) |

`Retry-After` has whole seconds. A reverse proxy can answer with errors of its own that have another body.

## Limits

These limits protect a node. Each node has its own:

| Limit | Value | Above it |
| --- | --- | --- |
| Open requests | [`SOUS_PUSH_MAX_CONCURRENT_REQUESTS`](../configuration/), 1,024 | `503` |
| Open requests of one API key, and of all apps with client tokens together | half of that | `429` |
| Time for a request | 30 seconds | `503` |
| Body when you send messages or import devices | 4 MiB | `413` |
| Body of a registration | 128 KiB | `413` |
| Body with events of sous-realtime | 256 KiB | `413` |
| Memory for all bodies together | 16 MiB | `503` |

The last quarter of the open requests and of the memory is only for bodies of at most 16 KiB. So a login code still gets through while large batches fill the node.

These limits are [settings of an API key](../configuration/#api-keys), and are off by default:

- **`requests_per_second` and `recipients_per_second`:** after a quiet second, all of that second can come at once. A batch counts all its recipients. A request with more recipients than the limit is accepted too, but then the next one has to wait longer.
- **`messages_per_user_per_minute`:** after a quiet minute, a user can get all messages of a minute at once. When one user of a request is above the limit, the whole request is refused. A request that has more messages for one user than the limit can never be accepted, so it gets `422 invalid_request` and no `Retry-After`.

## Topics

| Method and path | Permission / scope | Body / answer |
| --- | --- | --- |
| `POST /v1/apps/{app}/topics/{topic}/subscriptions` | `users:write` | `{ "add": [{ "user", "device"? }], "remove": [...] }` (at most 1,000 entries total). Answers `200 { "added", "removed" }` |
| `GET /v1/apps/{app}/users/{user}/topics` | `users:read` | `200 { "topics": [{ "topic", "device"? }] }` |
| `PUT /v1/apps/{app}/users/{user}/topics/{topic}` | `users:write` | Subscribes all devices of the user. `204` |
| `DELETE /v1/apps/{app}/users/{user}/topics/{topic}` | `users:write` | Removes all subscriptions of the user for this topic. `204` |
| `PUT /v1/client/topics/{topic}` | Client token `topics` | Subscribes the device in the token, or the whole user if no `device` claim is present. `204` |
| `DELETE /v1/client/topics/{topic}` | Client token `topics` | Unsubscribes the device in the token, or the whole user. `204` |

Topic names have 1 to 64 bytes without U+0000. See [Topics and segments](../../guides/topics-and-segments/).

## Segments and audiences

| Method and path | Permission | Body / answer |
| --- | --- | --- |
| `GET /v1/apps/{app}/segments` | `content:read` | `200 { "segments": [{ "name", "filter", "updated_at" }] }` |
| `PUT /v1/apps/{app}/segments/{name}` | `content:write` | `{ "filter": ... }`. Answers `200 { "name", "filter", "updated_at" }` |
| `GET /v1/apps/{app}/segments/{name}` | `content:read` | `200 { "name", "filter", "updated_at" }` or `404 not_found` |
| `DELETE /v1/apps/{app}/segments/{name}` | `content:write` | `204` or `404 not_found` |
| `POST /v1/apps/{app}/audiences/preview` | `content:read` | `"everyone"`, `{ "topic" }`, `{ "segment" }`, or `{ "filter" }`. Answers `200 { "devices", "users", "by_provider", "is_complete" }` |

Segment names have 1 to 64 bytes without U+0000. Filters allow a nesting depth of at most 5 and at most 50 leaf conditions. `POST /audiences/preview` scans pages for up to 5 seconds and sets `is_complete` to `false` if the budget expires. See [Topics and segments](../../guides/topics-and-segments/).

## Campaigns

A campaign sends one message to an audience. [Campaigns](../../guides/campaigns/) explains it with examples.

### Start a campaign

`POST /v1/apps/{app}/campaigns` answers `202` when the campaign is stored:

```json
{ "id": "cmp_01a2c2f022a773149e024342e89e9fa4" }
```

An [`Idempotency-Key`](#repeat-a-request-safely) works as with messages.

| Field | Rule |
| --- | --- |
| `audience` | Required. `"everyone"`, or an object with exactly one of `topic`, `segment` and `filter`, such as `{ "topic": "news" }`. An unknown segment gets `404` |
| `name` | Optional. A name for people, 1 to 128 bytes |
| `speed` | Optional. Devices for each minute and provider, at least 1. The default is that of the [app](../configuration/#campaigns), else 200,000 with Firebase and no limit with the others |
| `send_at`, `send_at_local` | Optional. As with [a message](#send-a-message). A local time is that of each device |
| `expires_in` | Optional. As with a message, but it counts from the start of each part |
| `group`, `only_when_needed`, `fallback_after` | Only for messages. A campaign with one of them gets `422` |

All other fields of [a message](#send-a-message) except `to` are the same, and so is the limit for the size.

### Preview a campaign

`POST /v1/apps/{app}/campaigns/preview` takes the same body, counts for at most 5 seconds, and sends nothing. It needs `campaigns:read` or `campaigns:write`.

```json
{
  "counts": { "send": 1420, "wait": 0, "fail": 12, "expire": 0, "reasons": { "category_off": 12 } },
  "payloads": [{ "provider": "apns", "size": 248, "limit": 4096, "headers": { "…": "…" }, "body": { "…": "…" } }],
  "parts": [{ "provider": "apns", "starts_at": "2027-01-05T09:00:00Z", "devices": 1432 }],
  "assumptions": [{ "code": "provider_decides", "sentence": "The provider can still refuse a message." }],
  "is_complete": true
}
```

- **`counts`, `payloads` and `assumptions`** are as in the [preview of a message](#preview-a-message). They count devices at the time when the campaign comes to them.
- **`parts`** has the devices of each provider and start. A part without devices is only there when the campaign has one start for all.
- **`is_complete`** is `false` when there was no time to count all.

### Read a campaign

`GET /v1/apps/{app}/campaigns/{id}`:

```json
{
  "id": "cmp_01a2c2f022a773149e024342e89e9fa4",
  "name": "Spring sale",
  "status": "running",
  "story": [{ "at": "2027-01-05T09:00:00.12Z", "step": "queued" }],
  "counts": {
    "scanned": 600000,
    "devices": 598200,
    "accepted": 590000,
    "failed": 1200,
    "stopped": 0,
    "delivered": null,
    "opened": null
  },
  "reasons": { "device_gone": 1200 },
  "per_minute": 197066,
  "parts": [
    {
      "provider": "fcm",
      "starts_at": "2027-01-05T09:00:00Z",
      "state": "active",
      "reason": {
        "code": "campaign_speed",
        "sentence": "The campaign sends at its own speed.",
        "remedy": "Raise `speed`."
      }
    }
  ],
  "started_at": "2027-01-05T09:00:00Z",
  "finished_at": null
}
```

- **`status`** is `scheduled`, `running`, `paused`, `finished` or `cancelled`.
- **`counts`** has the devices that were looked at (`scanned`), those of the audience (`devices`), and what became of them. `delivered` and `opened` are `null` when they are not known.
- **`per_minute`** is the average of deliveries that ended since the start.
- **`state`** of a part is `active`, `paused` or `done`. `reason` says why it waits.

### List campaigns

`GET /v1/apps/{app}/campaigns` answers `{ "campaigns": […], "next_cursor": null }` with the newest first, each as above. `status`, `limit` and `cursor` in the query work as in the [list of messages](#list-messages).

### Pause, resume and cancel

`POST /v1/apps/{app}/campaigns/{id}/pause`, `/resume` and `/cancel` have no body. They answer with the campaign as above, or with `409 already_finished` after its end.

### Ask why a user got nothing from a campaign

`GET /v1/apps/{app}/campaigns/{id}/users/{user}`:

```json
{
  "campaign": "cmp_01a2c2f022a773149e024342e89e9fa4",
  "user": "ann",
  "certainty": "derived",
  "status": null,
  "reason": { "code": "not_in_audience", "sentence": "The campaign was not for this user." },
  "counts": { "scanned": 600000, "…": "…" },
  "devices": [
    {
      "device": "ann-phone",
      "provider": "apns",
      "certainty": "derived",
      "status": null,
      "reason": { "code": "not_in_audience", "…": "…" }
    }
  ]
}
```

- **`certainty`** is `recorded`, `derived` or `unknown`. The [guide](../../guides/campaigns/#ask-why-a-user-got-nothing) explains them.
- **`status`** is `null` when it is not known, or when the campaign sent nothing to the user.
- **`counts`** are those of the whole campaign, and `null` when its records are deleted.

## Import devices

`POST /v1/apps/{app}/devices/import` stores up to 1,000 devices that another server has sent to with Firebase. The command `sous-push import` makes these requests for a whole file, and [Moving from Firebase](../../guides/moving-from-firebase/) shows it.

```sh
curl https://push.example.com/v1/apps/shop/devices/import \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "rows": [
      { "user": "ann", "token": "<FCM token>", "platform": "android", "topics": ["news"] },
      { "user": "bob", "fid": "<Firebase installation ID>", "platform": "ios" },
      { "user": "eve", "token": "<FCM token>", "platform": "pager" }
    ],
    "read_topics": false
  }'
```

| Field of a row | Rule |
| --- | --- |
| `token` or `fid` | Required. Exactly one of them: a registration token or a Firebase installation ID |
| `user` | Required. 1 to 255 bytes |
| `platform` | Required, as in a [registration](#register-a-device) |
| `topics` | Optional. Up to 2,000 topics of the user, each with 1 to 64 bytes |
| `language`, `time_zone`, `app_version`, `attributes` | Optional, as in a [registration](#register-a-device) |

`read_topics` is optional. With `true`, sous-push also reads the topics that each new device has in Firebase. This needs the role Firebase Cloud Messaging API Admin, otherwise the answer is `409 credentials_refused`.

The answer is always `200`, also when rows are not valid:

```json
{
  "imported": 2,
  "known": 0,
  "invalid": [
    { "row": 2, "code": "invalid_request", "message": "platform must be one of `ios`, `macos`, …" }
  ]
}
```

- **`imported`** counts the devices that are new. Their IDs begin with `fcm-`, and the same address always gets the same ID.
- **`known`** counts the rows that changed nothing, because the device or its address is here already. A row never replaces a registration, and does not add topics to a device that is known. So the same request can be sent again.
- **`invalid`** has the position of each wrong row, from 0. The message never quotes the row.

| `code` of a row | Meaning |
| --- | --- |
| `invalid_request` | A field is missing, unknown or wrong, or a topic in Firebase has more than 64 bytes |
| `too_many_devices` | The user has 100 devices already. An import removes none of them |
| `device_gone` | With `read_topics`: Firebase does not know the address any more |
| `address_invalid` | With `read_topics`: Firebase says that this is no address |

Reading topics can take long, and ends after 20 seconds. The answer is then `503 unavailable`. The devices that were read until then are imported, so the same request goes on with the others. Send about 200 rows at a time with `read_topics`.

## Preferences

Always available for every app. See [Preferences](../../guides/preferences/).

| Method and path | Auth / permission | Body / answer |
| --- | --- | --- |
| `GET /v1/apps/{app}/users/{user}/preferences` | `users:read` | `200 { "categories": { "<key>": { "name", "is_on", "is_required" } } }` |
| `PATCH /v1/apps/{app}/users/{user}/preferences` | `users:write` | `{ "<key>": true \| false, ... }`. Merges updates and answers `200 { "categories": ... }` |
| `GET /v1/client/preferences` | client token (`preferences`) | `200 { "categories": ... }` for the token's user |
| `PATCH /v1/client/preferences` | client token (`preferences`) | `{ "<key>": true \| false, ... }` for the token's user. Answers `200 { "categories": ... }` |

- At most 100 categories per `PATCH` request; category names must be 1 to 64 bytes without U+0000 and must not be duplicated.
- When `apps.<app>.categories` is configured, unknown categories answer `422 unknown_category`.
- Turning off a category marked `required = true` answers `422 invalid_request`.

## Templates

Available when `[<app>.templates]` is configured; otherwise every endpoint below and any request with a `template` field answers `409 feature_off`. See [Templates](../../guides/templates/).

| Method and path | Permission | Body / answer |
| --- | --- | --- |
| `GET /v1/apps/{app}/templates` | `content:read` | `200 { "templates": [{ "name", "version", "variables", "languages" }] }` |
| `PUT /v1/apps/{app}/templates/{name}` | `content:write` | `{ "languages": { "en": { "title"?, "subtitle"?, "text"? } } }`. Answers `200 { "name", "version", "variables", "languages" }` with bumped `version` |
| `GET /v1/apps/{app}/templates/{name}` | `content:read` | `200 { "name", "version", "variables", "languages" }` or `404 not_found` |
| `DELETE /v1/apps/{app}/templates/{name}` | `content:write` | `204` or `404 not_found` |
| `POST /v1/apps/{app}/templates/{name}/preview` | `content:read` | `{ "language"?, "variables"? }`. Answers `200 { "language", "title"?, "subtitle"?, "text"? }` |

- Template names have 1 to 64 bytes without U+0000.
- Each template has 1 to 50 BCP 47 language tags (including `apps.<app>.templates.fallback_language`) and at most 64 distinct `{{ name }}` variables across all languages.
- Missing variables answer `422 missing_variable`; unknown variables or invalid values answer `422 invalid_request`.

## Live Activities

Available when `[<app>.live_activities]` is configured; otherwise every endpoint below answers `409 feature_off` naming `apps.<app>.live_activities`. See the [Live Activities guide](../../guides/live-activities/).

| Method and path | Auth / permission | Body and answer |
| --- | --- | --- |
| `PUT /v1/client/devices/{device}/activity-start-tokens/{kind}` | client token (`devices`) | `{ "token": "<hex>" }`. Stores or replaces the push-to-start token (iOS 17.2+). Answers `204`. |
| `PUT /v1/client/devices/{device}/activities/{name}` | client token (`devices`) | `{ "kind": "<attributes-type>", "token": "<hex>" }`. Stores or replaces the per-activity update token (12 h TTL). Answers `204`. |
| `DELETE /v1/client/devices/{device}/activities/{name}` | client token (`devices`) | Deletes the device's update token for `{name}`. Answers `204`. |
| `POST /v1/apps/{app}/activities` | `messages:send` | `{ "to", "kind", "name", "attributes", "state", "alert"?, "channel"?, "environment"?, "stale_at"?, "urgency"?, "expires_in"? }`. Starts a Live Activity; `channel` sets `aps.input-push-channel` (iOS 18+). Supports `Idempotency-Key`. Answers `202 { "id" }` (`200` on repeat). |
| `POST /v1/apps/{app}/activities/preview` | `messages:send` | Same body as `POST /activities`. Answers `200` preview without sending. |
| `POST /v1/apps/{app}/activities/{name}/updates` | `messages:send` | `{ "state", "alert"?, "stale_at"?, "urgency"?, "expires_in"?, "environment"?, "to"? }`. Targets the broadcast channel if `{name}` is a channel, otherwise up to 1,000 registered devices (`422 too_many_recipients` above 1,000). Supports `Idempotency-Key`. Answers `202 { "id" }`. |
| `POST /v1/apps/{app}/activities/{name}/updates/preview` | `messages:send` | Same body as `/updates`. Answers `200` preview without sending. |
| `POST /v1/apps/{app}/activities/{name}/end` | `messages:send` | Same as `/updates`, plus optional `"dismiss_at"` (RFC 3339). Supports `Idempotency-Key`. Answers `202 { "id" }`. |
| `POST /v1/apps/{app}/activities/{name}/end/preview` | `messages:send` | Same body as `/end`. Answers `200` preview without sending. |
| `GET /v1/apps/{app}/activity-channels` | `content:read` | Answers `200 { "channels": [{ "name", "environment", "channel_id", "stores", "created_at" }] }`. |
| `POST /v1/apps/{app}/activity-channels` | `content:write` | `{ "name", "stores": 0 \| 1, "environment"?: "production" \| "sandbox" }`. Creates a channel at Apple. Answers `201` with the channel object, or `409 channel_exists`. |
| `DELETE /v1/apps/{app}/activity-channels/{name}` | `content:write` | Optional `?environment=production\|sandbox`. Deletes the channel at Apple and in sous-push. Answers `204` or `404 not_found`. |

- Device Live Activity payloads have a 4,096-byte limit; broadcast channel payloads have a 5,120-byte limit. Broadcast channels with `stores: 0` always send `apns-expiration: 0`.
- When APNs answers `410` for a Live Activity token, sous-push deletes only that row in `activities` and never removes the device.
- Live Activities cannot be encrypted; when `encryption.required = true`, deliveries are skipped with `not_supported`.

## User status

Available when `[<app>.only_when_needed]` is configured; otherwise `PUT /v1/apps/{app}/users/{user}/status` answers `409 feature_off`. See [Only when needed](../../guides/only-when-needed/).

| Method and path | Auth / permission | Body and answer |
| --- | --- | --- |
| `PUT /v1/apps/{app}/users/{user}/status` | `users:write` | `{ "online": true \| false }`. Counts for `online_for` seconds. Answers `204` |
| `POST /v1/apps/{app}/user-status-events` | Signature of sous-realtime | The [body of its webhooks](../../../sous-realtime/guides/webhooks/#body), up to 256 KiB. Answers `204` |

- The newest status of a user counts, by the time of the report or the `timestamp` of the event.
- `user-status-events` answers `401 unauthorized` whenever the app, `[<app>.only_when_needed]`, or `realtime_secrets` is not configured, or the signature is missing, wrong, or older than five minutes (so unauthenticated callers cannot probe app names or features).
- Events other than `user.online` and `user.offline`, and those whose user or time cannot be read, are ignored.

## Read and clear

Both endpoints stop deliveries that wait, for every app. They clear notifications on the other devices only when `[<app>.clear_everywhere]` is configured. See [Reading and clearing](../../guides/reading-and-clearing/).

| Method and path | Auth / permission | Body and answer |
| --- | --- | --- |
| `POST /v1/apps/{app}/users/{user}/read` | `users:write` | One of `{ "messages": ["msg_…"] }`, `{ "replace_key": "…" }` and `{ "group": "…" }`. Answers `200 { "stopped", "cleared" }` |
| `POST /v1/client/read` | client token (`read`) | The same for the user of the token |

- `messages` has 1 to 100 IDs. IDs of other users and other apps are ignored. `replace_key` has up to 255 bytes and `group` up to 128, both without U+0000. The body has up to 16 KiB.
- `stopped` is the number of deliveries that ended with `already_read`. `cleared` is the number of notifications that the devices will clear, and 0 without `clear_everywhere`.
- `group` answers `409 feature_off` without `[<app>.grouping]`.
- A push that clears has `sous_push.clear`, a list of up to 20 texts with 22 characters. Each is the `apns-collapse-id` or the tag of a notification.

## Tracking

Available when `[<app>.tracking]` is configured on at least one app; otherwise `POST /v1/client/track` answers `409 feature_off` naming `apps.<app>.tracking`. No API key or client token is required — each event is authenticated by the signed 48-character token from `sous_push.token`. CORS preflight is enabled for configured `client_origins`. See [Delivery and open tracking](../../guides/tracking/).

| Method and path | Auth | Body and answer |
| --- | --- | --- |
| `POST /v1/client/track` | Signed tracking token per event | `{ "events": [{ "token": "<48 chars>", "event": "delivered" \| "opened", "at"?: "<RFC 3339>" }] }` (1 to 100 events, body up to 32 KiB). Answers `204`. |

- Forged, malformed, foreign-app, and expired (older than [retention](../configuration/#retention)) tokens are silently ignored so they never fail valid sibling events in the same batch.
- Repeated reports preserve the first recorded timestamp (`delivered_at` / `opened_at`) and emit `message.opened` webhooks at most once (only when a webhook explicitly subscribes to `message.opened`).
- `GET /v1/apps/{app}/messages/{id}/deliveries` includes `"tracking": "unknown"` when tracking is off; when on, deliveries include `delivered_at` and `opened_at` once reported (and corresponding `delivered` / `opened` steps in `story`).
- `GET /v1/apps/{app}/campaigns/{id}` reports `counts.delivered` and `counts.opened` as `null` whenever unknown (tracking off or no reports received yet), and exact unique device counts once reports arrive.

## Confirm a device

```http
POST /v1/client/devices/{device}/confirm
Authorization: Bearer <client-token>
Content-Type: application/json

{ "code": "<code from notification.data.sous_push.confirm>" }
```

Confirms a UnifiedPush device endpoint when `[<app>.unified_push]` has `confirm = true`. Answers `204 No Content` on success.

- **Authentication:** requires a [client token](#client-tokens) with `"devices"` in `can` (the default). If `device` is set in the token, it must match `{device}`.
- **How it works:** when `confirm = true`, registering a new or changed UnifiedPush endpoint stores only the SHA-256 hash of a 256-bit random code and queues an urgent encrypted push carrying `notification.data.sous_push.confirm`. Until confirmed (within 1 hour), regular messages and previews skip the device with `endpoint_not_confirmed`. Re-registering the same endpoint after confirmation stays confirmed.
- **Errors:** `409 feature_off` (naming `apps.<app>.unified_push` or `apps.<app>.unified_push.confirm`) when off, `403 forbidden` when missing permission or device scope, `404 not_found` when the device does not exist or was removed, `422 invalid_request` when the code is malformed, wrong, already used, or expired. See [UnifiedPush](../../providers/unifiedpush/#optional-endpoint-confirmation).

## Direct connection

```http
GET /v1/client/socket
Authorization: Bearer <client-token>
Upgrade: websocket
Connection: Upgrade
```

Opens a persistent WebSocket for direct notification delivery when `[<app>.direct]` is configured.

- **Authentication:** requires a [client token](#client-tokens) with `"socket"` in `can` and the device ID in `device`. The connection receives only messages for that `(app, user, device)`.
- **Errors:** `409 feature_off` (naming `apps.<app>.direct`) when direct transport is off, `403 forbidden` when `socket` scope or `device` is missing, `401 unauthorized` for an invalid or expired token, `503 unavailable` when the node has reached its connection limit (10,000 per node).
- **Frames:** sous-push sends one JSON notification frame per delivery and marks it `accepted` (and `delivered`) when the client replies `{"received": "<id>"}`. Unacknowledged messages time out after 30 seconds, closing the socket and parking undelivered work as `device_offline`. A second connection for the same `(app, user, device)` replaces the first cleanly. See [Direct WebSocket](../../providers/direct/).

## Huawei receipts

Available when `[<app>.harmonyos]` and `[<app>.harmonyos.receipts]` are configured. Whenever the app, `[<app>.harmonyos]`, or `[<app>.harmonyos.receipts]` is not configured, `POST /v1/apps/{app}/huawei-receipts` answers `401 unauthorized` so unauthenticated callers cannot probe app names or features. See [HarmonyOS Next](../../providers/harmonyos/#delivery-receipts).

| Method and path | Auth | Body and answer |
| --- | --- | --- |
| `POST /v1/apps/{app}/huawei-receipts` | `X-HUAWEI-CALLBACK-ID` HMAC-SHA256 header | `{ "statuses": [{ "token", "deliveryStatus": { "result", "timestamp" }, ... }] }` (up to 100 entries, body up to 256 KiB). Answers `200 { "code": "0", "message": "success" }`. |

- Signature format: `X-HUAWEI-CALLBACK-ID: timestamp=<ts>; nonce=<nonce>; value=<Base64(HMAC-SHA256(key, ts + nonce + user))>`. Requests with a missing, invalid, or older-than-5-minute signature answer `401 unauthorized`.
- Result codes `2` (app uninstalled) and `5` (token mismatch) remove matching devices that have not re-registered after the receipt's timestamp, emit `device.removed`, and ignore duplicates idempotently.
- Recoverable codes (`6` notifications off, `10` inactive, `0` delivered, `102`/`256` frequency control) keep the device.
