---
title: Sending
description: Send messages to users, choose their urgency and expiry, replace or cancel them, and know what is repeated.
order: 2
---

A message is one text for one or more users. Your backend sends it with one request, and sous-push does the rest.

## Send a message

```sh
curl https://push.example.com/v1/apps/shop/messages \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: order-1042-shipped' \
  -d '{
    "to": { "user": "ann" },
    "title": "Your order is on its way",
    "text": "The courier will be there between 12:00 and 13:00.",
    "link": "https://shop.example/orders/1042",
    "category": "orders"
  }'
```

The answer is `202` with the ID of the message:

```json
{ "id": "msg_01a2c2ed337e778083af1b34e25cd226" }
```

The message is stored on the disk before the answer. If the server stops after that, the message is sent when it runs again, unless it has expired by then. Store the ID with your order, so that you can [read its story](../stories-and-preview/#read-the-story) later.

A wrong request is refused as a whole, with a message that says what is wrong. [The API reference](../../reference/api/) has all fields and errors.

## Who gets it

`to` has exactly one of these:

| Field | Example | Who gets it |
| --- | --- | --- |
| `user` | `"ann"` | All devices of one user |
| `users` | `["ann", "bob"]` | All devices of up to 1,000 users |
| `device` | `{ "user": "ann", "device": "phone" }` | One device |
| `devices` | `[{ "user": "ann", "device": "phone" }]` | Up to 1,000 devices |

- A user or a device that is named twice gets the message once.
- A user without a device is not an error. The message goes to the others, and its story says who had none.
- The devices are looked up when the message is sent. One that registers later does not get it.
- Each user gets the same text. For personal texts, send [one message for each user](#send-many-messages).

## What it says

| Field | Meaning |
| --- | --- |
| `title`, `subtitle`, `text` | What the device shows. At least one is needed. Only Apple has a subtitle; elsewhere it becomes a part of the text |
| `link` | A complete URL that your app or the browser opens. For browsers it is needed, unless the app has a [`default_link`](../../reference/configuration/) |
| `data` | An object with texts for your app, such as `{ "order": "1042" }` |

**The providers limit the size to about 4 KB**, for the texts, the link and the data together. Up to 2,500 bytes normally fit everywhere. A message that is too large for one of the providers of the app is refused:

```json
{
  "error": {
    "code": "payload_too_large",
    "message": "the message has 5147 bytes for apns, which allows 4096"
  }
}
```

**Apple and Google can read what a message says.** Browsers get it encrypted. For something secret, send a text without details and the ID in `data`, and let the app load the rest from your backend.

## How urgent it is

| `urgency` | For | Apple | Android | Browsers |
| --- | --- | --- | --- | --- |
| `low` | News that can wait | Arrives when it costs little battery, without a sound or light | Normal priority, can be delayed while the phone sleeps | `low` |
| `normal`, the default | Most messages | At once | High priority | `normal` |
| `urgent` | Login codes, calls, warnings | At once, and marked as time-sensitive | High priority | `high` |

- Urgent messages overtake all others on their way through sous-push. They have reserved places in memory, in the database and at the connections, so many other messages cannot hold up a login code.
- Apple shows a time-sensitive message during a Focus only if the [app has that capability](../../clients/ios-and-macos/) and the user allows it.
- Do not send everything as urgent. It then overtakes nothing, and users turn it off.

## What kind of message it is

`category` is a name of your own, such as `orders` or `chat`. On Android it is the ID of the [notification channel](../../clients/android/), which the app has to create. Apple groups notifications by it. You can also [list messages](../stories-and-preview/#find-a-message) by category.

If the [configuration](../../reference/configuration/) lists the categories of the app, sous-push refuses any other one. That finds typing mistakes. Without the list, it accepts all.

## When it is too late

`expires_in` says for how many seconds the message is useful, up to 28 days:

| Message | `expires_in` |
| --- | --- |
| A login code that is valid for five minutes | `300` |
| A courier who comes today | `28800` |
| A call that rings now | `0` |

- Without it, the `default_expiry` of the app holds, which is a day.
- Providers get the time too. If the device is offline, they keep the message for it until then.
- With `0`, sous-push tries once, and the provider keeps nothing. A device that is offline does not get the message.

**A message that cannot make it in time fails at once.** If a provider asks for a pause that ends after the expiry, sous-push does not wait for that. The message fails with the reason of the provider, and the [webhook](../webhooks/) `message.failed` tells your backend while an email or an SMS still helps.

## Replace an older message

With a `replace_key`, a newer message takes the place of an older one, such as the score of a game:

```json
{ "to": { "user": "ann" }, "title": "Goal!", "text": "2:0", "replace_key": "match-7" }
```

- On the device, the new notification replaces the old one instead of appearing next to it.
- If the older message still waits when the new one has its turn, it is not sent any more to users of the new one. Its deliveries end as `replaced`. This is also true when it comes back to sous-push, because a provider could not take it or a node stopped. When a node has much to send, the older one can have its turn first. Then it goes out before the new one.
- Give all messages with one key the same `urgency`. Urgent messages overtake the others. If you send two at almost the same moment with different urgencies, the older one can go out last, and stay on the screen. With several nodes, or when a connection breaks at that moment, this can also happen with the same urgency.
- Keep `SOUS_PUSH_RETENTION_DAYS` longer than the `expires_in` of messages with a key. Otherwise the record of the new message can be deleted while the older one still waits, and then the older one is sent.
- An older message that ended as `replaced` does not come back when you cancel the new one.
- If the new message then expires before it can be sent, the user gets neither, although the older one was valid for longer. So give the new one enough time in `expires_in`.
- The key is for the whole app, so use another one for another game or order.

## Send many messages

A request can have up to 1,000 messages, each with its own users and texts:

```sh
curl https://push.example.com/v1/apps/shop/messages/batch \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: evening-2026-12-29' \
  -d '{
    "messages": [
      { "to": { "user": "ann" }, "title": "Ann, your table is ready" },
      { "to": { "user": "bob" }, "title": "Bob, your table is ready" }
    ]
  }'
```

- The answer has the IDs in the same order.
- All messages of the request are accepted, or none. The error names the wrong one, such as `messages[1]: a message needs a title, a subtitle or a text`.
- All together can have 10,000 recipients.
- For the same text to many users, use one message with `users`. It costs much less than one message for each.

## Repeat a request safely

A request can time out although the message was stored. With an `Idempotency-Key` you can repeat it without sending twice: the answer is then `200` with the ID of the first message.

- Use something that names the reason for the message, such as `order-1042-shipped`. A random key only helps if you keep it for the repeat.
- The key is kept for 24 hours. For another body, the answer is `409` with `idempotency_conflict`.
- After `429` and `503`, wait as long as the header `Retry-After` says, and send the same request again.

## Cancel a message

```sh
curl -X POST https://push.example.com/v1/apps/shop/messages/<id>/cancel \
  -H 'Authorization: Bearer <key>'
```

```json
{
  "id": "msg_01a2c2f46701746f9a2e50e77381a712",
  "status": "accepted",
  "cancelled": 1,
  "not_cancelled": 1
}
```

Cancelling stops the deliveries that wait. It cannot call back what a provider has accepted, and does not remove a notification from a device. Most messages have gone out before anybody can cancel them. The answer is then `409`, with `already_finished` or `already_sending`.

## What happens when a provider has a problem

sous-push tries again until the message expires. There is no limit to the number of tries.

| What happened | When it tries again |
| --- | --- |
| Apple answers that it is not available | After 15 minutes, as Apple asks. [`retry_after`](../../reference/configuration/) changes it for the app |
| Firebase or a push service answers that it is not available | After 10 seconds, then twice as long each time. If it names a time, all messages to it wait that long |
| A provider asks to slow down | After a minute, then twice as long each time |
| No connection to the provider | After a second, then twice as long each time, up to a minute |
| No answer within 30 seconds, or the connection broke before it | After 10 seconds, then twice as long each time |
| Apple or Firebase refuses your credentials | After a minute, then twice as long each time, up to 15 minutes. An [alert](../webhooks/) tells you |

- If a provider names a longer time itself, sous-push waits that long. Otherwise a wait doubles up to an hour. Each wait is up to a fifth longer than here, so that not all messages come back at the same moment.
- When most answers of a provider are failures, sous-push pauses it for all messages of the app and tries with single ones. An outage therefore does not cost a request for each message.
- Everything else, such as an address that the provider does not know, is final. The delivery fails at once. This is also true when a browser's push service [refuses your credentials](../../providers/web-push/#problems).

[Apple](../../providers/apns/), [Firebase](../../providers/fcm/) and [Web Push](../../providers/web-push/) list the answers of each provider.

## When a message can arrive twice

sous-push sends a message again when it cannot know whether the provider got it. No sender can avoid this, because a provider does not answer the question. There are two cases:

- **A server crashes**, or loses its database, after it sent messages and before it stored the results. Only deliveries that were on the way at that moment are repeated, [usually a few](../hosting/#when-a-node-crashes). A server that is stopped normally repeats nothing.
- **A provider does not answer,** or the connection breaks before its answer. The reason in the story is then `no_answer`.

The repeat carries the same identifiers as the first one. Where the platform can, it replaces the first notification, and the user sees only one. If your app does something when it receives a message, compare the ID in it with those it has seen.

After a crash, the messages that were with that server wait up to 35 seconds until another one takes them over, urgent ones too. [Hosting](../hosting/#when-a-node-crashes) says more about this.
