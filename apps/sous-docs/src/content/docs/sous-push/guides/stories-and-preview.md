---
title: Stories and preview
description: Find out what would happen to a message, what happened to it, and why a user did not get it.
order: 3
---

Every message can explain itself. Three requests answer three questions:

| Question | Request |
| --- | --- |
| What would happen if I sent this now? | [Preview](#preview-a-message) |
| What happened to this message? | [Story](#read-the-story) |
| Why did this user not get it? | [Why not](#ask-why-a-user-got-nothing) |

The answers cannot contradict each other. The code that decides whether a delivery is sent, waits or ends exists once, and sending, the preview and the retries all ask it. Whatever it decides against sending has a reason.

## Preview a message

Send the body of a message to `/messages/preview`. The rest stays the same:

```sh
curl https://push.example.com/v1/apps/shop/messages/preview \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{
    "to": { "users": ["ann", "bob"] },
    "title": "Your order is on its way",
    "text": "The courier will be there between 12:00 and 13:00.",
    "category": "orders"
  }'
```

sous-push looks up the devices, applies all rules and builds the payloads. It stores nothing and asks no provider. A body that sending would refuse is refused here with the same error.

Here, `ann` has an iPhone and an Android tablet, and `bob` has no device:

```json
{
  "devices": [
    {
      "user": "ann",
      "device": "phone-1",
      "provider": "apns",
      "verdict": "send",
      "at": "now",
      "payload": 0
    },
    {
      "user": "ann",
      "device": "tablet",
      "provider": "fcm",
      "verdict": "send",
      "at": "now",
      "payload": 1
    },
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
  "counts": { "send": 2, "wait": 0, "fail": 1, "expire": 0, "reasons": { "no_device": 1 } },
  "payloads": [
    {
      "provider": "apns",
      "size": 241,
      "limit": 4096,
      "headers": {
        "apns-collapse-id": "AaLC7Rp7c2KNajj6KT95BA",
        "apns-expiration": "1798653048",
        "apns-priority": "10",
        "apns-push-type": "alert",
        "apns-topic": "com.example.shop"
      },
      "body": {
        "aps": {
          "alert": {
            "body": "The courier will be there between 12:00 and 13:00.",
            "title": "Your order is on its way"
          },
          "interruption-level": "active",
          "sound": "default",
          "thread-id": "orders"
        },
        "sous_push": { "id": "msg_01a2c2ed1a7b73628d6a38fa293f7904" }
      }
    },
    {
      "provider": "fcm",
      "size": 178,
      "limit": 4096,
      "headers": { "content-type": "application/json" },
      "body": {
        "message": {
          "android": {
            "notification": { "channel_id": "orders", "tag": "AaLC7Rp7c2KNajj6KT95BA" },
            "priority": "HIGH",
            "ttl": "86400s"
          },
          "data": { "sous_push": "{\"id\":\"msg_01a2c2ed1a7b73628d6a38fa293f7904\"}" },
          "notification": {
            "body": "The courier will be there between 12:00 and 13:00.",
            "title": "Your order is on its way"
          }
        }
      }
    }
  ],
  "assumptions": [
    {
      "code": "provider_decides",
      "sentence": "The provider can still refuse a message."
    }
  ]
}
```

### What would happen on each device

`devices` has up to 100 entries, and `more` says how many are missing. `counts` is always about all of them. The [`verdict`](../../reference/api/#preview-a-message) says what would happen, and `reason` says why, unless it is `send`. With `messages_per_minute`, the end of a wait in `at` is an estimate.

### What the provider would get

`payloads` has each different payload once, and `payload` of a device is its position in that list. This is what sous-push would send now, without what differs for each device, which is the address, and without the credentials. The ID of the message in it is only an example, and the time when the message expires counts from the preview. For browsers, the body is shown as it is before the encryption. `size` counts against `limit`, which is the one of the provider.

### What a preview cannot know

`assumptions` lists [what the answer takes for granted](../../reference/api/#preview-a-message), at least that the provider does not refuse the message. A preview also cannot say whether a device will show the message. It counts as a request of your API key, but not against its [limits](../../reference/configuration/) for recipients and for users.

## Read the story

```sh
curl https://push.example.com/v1/apps/shop/messages/<id> \
  -H 'Authorization: Bearer <key>'
```

Firebase had a short problem when this message was sent:

```json
{
  "id": "msg_01a2c2f19a2a74f792425d5bfcf67487",
  "app": "shop",
  "status": "accepted",
  "urgency": "normal",
  "category": null,
  "created_at": "2026-12-29T17:55:43.274Z",
  "finished_at": "2026-12-29T17:55:53.396Z",
  "recipients": 1,
  "accepted": 1,
  "failed": 0,
  "stopped": 0,
  "story": [{ "at": "2026-12-29T17:55:43.274Z", "step": "queued" }],
  "deliveries": [
    {
      "user": "ann",
      "device": "phone",
      "provider": "fcm",
      "status": "accepted",
      "tries": 2,
      "story": [
        { "at": "2026-12-29T17:55:43.276Z", "step": "sent" },
        {
          "at": "2026-12-29T17:55:43.278Z",
          "step": "waiting",
          "until": "2026-12-29T17:55:53.294Z",
          "reason": {
            "code": "provider_unavailable",
            "sentence": "The provider answered that it cannot take messages now.",
            "remedy": "Nothing. Use another way for messages that cannot wait.",
            "answer": "status 503"
          }
        },
        { "at": "2026-12-29T17:55:53.396Z", "step": "retried", "try": 2 },
        { "at": "2026-12-29T17:55:53.396Z", "step": "accepted" }
      ]
    }
  ],
  "next_deliveries": null
}
```

A **delivery** is the message for one device. It has a story of its own. The story of the message itself comes before that: it was queued, and it may have waited in sous-push before its devices were looked up.

`recipients` counts the users or devices that the request named. `accepted`, `failed` and `stopped` count deliveries, so a user with three devices counts three times there. The answer has the first 100 deliveries. If there are more, `next_deliveries` is the `cursor` for `GET /v1/apps/shop/messages/<id>/deliveries`.

### Steps

| `step` | Meaning |
| --- | --- |
| `queued` | sous-push has stored the message |
| `waiting` | It waits, for the reason in `reason` and, if that is known, until the time in `until` |
| `sent` | The first try: the request went to the provider |
| `retried` | Another try, with its number in `try` |
| `accepted` | The provider took it |
| `failed` | It could not be sent, or the provider refused it |
| `cancelled` | Your backend cancelled it, or its user was deleted |
| `expired` | The message was too late before it could be sent |
| `replaced` | A newer message with the same replace key took its place |

A delay of more than a second always has an entry with its reason. A story has at most 40 entries. In a longer one, the middle is missing, and `{ "omitted": 12 }` says how many entries that are.

### Status

A delivery ends with one of the last five steps, and that is its `status`. Before that it is `waiting` or not listed yet. The [`status` of a message](../../reference/api/#read-a-message) sums up its deliveries. One that a provider took is enough for `accepted`, although others may have failed. Look at `failed` too.

### Reasons

| Field | For |
| --- | --- |
| `code` | Your program. A code never changes its meaning |
| `sentence` | People. It says what happened |
| `remedy` | People. It says what to do, if anything can be done |
| `answer` | The word of the provider, such as `BadDeviceToken` in the documentation of Apple, or the status of its answer |

[Reasons](../../reference/reasons/) lists all codes.

## Ask why a user got nothing

You often know the user and the message, and want one answer. For `bob` from the preview:

```sh
curl https://push.example.com/v1/apps/shop/messages/<id>/users/bob \
  -H 'Authorization: Bearer <key>'
```

```json
{
  "message": "msg_01a2c2f195fc72b489eec19d9c3e76ae",
  "user": "bob",
  "certainty": "recorded",
  "status": "failed",
  "reason": {
    "code": "no_device",
    "sentence": "The user has no device.",
    "remedy": "Register a device of the user first."
  },
  "story": [{ "at": "2026-12-29T17:55:42.204Z", "step": "queued" }],
  "deliveries": [
    {
      "user": "bob",
      "device": null,
      "provider": null,
      "status": "failed",
      "reason": {
        "code": "no_device",
        "sentence": "The user has no device.",
        "remedy": "Register a device of the user first."
      },
      "tries": 0,
      "story": [
        {
          "at": "2026-12-29T17:55:42.206Z",
          "step": "failed",
          "reason": {
            "code": "no_device",
            "sentence": "The user has no device.",
            "remedy": "Register a device of the user first."
          }
        }
      ]
    }
  ]
}
```

- `status` and `reason` are one answer for all devices of the user. The best one counts: if one of three devices got the message, the status is `accepted`.
- If the message does not name the user, `status` is `null` and the reason is `not_a_recipient`. A user whose data you [deleted](../devices/#delete-a-user) gets the same answer, also for a message that did go out.
- `certainty` is `recorded` when the answer comes from the records. For a message that is older than those, it is `unknown` with the reason `records_deleted`. sous-push does not guess.

## When a message was accepted but nobody saw it

**"Accepted" means that the provider took the message.** After that, no provider tells sous-push what happened to a single message. The most common causes are on the device:

- The user has turned notifications off for the app, or never allowed them.
- A Focus, Do Not Disturb or a summary holds it back. An [urgency](../sending/#how-urgent-it-is) of `low` arrives without a sound.
- The device is offline. The provider keeps the message until it expires. With `"expires_in": 0` it keeps nothing.
- On Android, the app has not created the [channel](../../clients/android/) that `category` names, or the user has turned that channel off.
- In a browser, the [service worker](../../clients/web/) does not show it.
- A newer message with the same replace key has replaced it.
- The app was deleted. The provider often reports this only with the next message, which then ends as `device_gone`.

To find out which one it is, look at the payload in a preview, and send a message to a device that you have in your hand.

## Find a message

```sh
curl 'https://push.example.com/v1/apps/shop/messages?user=ann&status=failed&limit=20' \
  -H 'Authorization: Bearer <key>'
```

The newest messages come first. You can filter by `status`, `category`, `user` and the time of the request, with `from` and `to`. `next_cursor` leads to the next page as `cursor`.

**A page can have fewer messages than `limit`, or none, although older ones follow.** There is no index of users, because it would cost more than all other work for a message. sous-push reads backwards through all messages of the time and stops after a while. Go on until `next_cursor` is `null`, or name a short time with `from` and `to`. If you know the message, asking [why](#ask-why-a-user-got-nothing) is much faster.

## What is in a story, and for how long

- A story never has the text of a message, an address or a key. When a message is finished, its text is deleted.
- It has the IDs of your users and devices. Use IDs that say nothing about a person, so no email addresses.
- Stories are kept for [`SOUS_PUSH_RETENTION_DAYS`](../../reference/configuration/#retention) after the message is finished, 30 by default.
- When you [delete a user](../devices/#delete-a-user), that user disappears from all stories.
