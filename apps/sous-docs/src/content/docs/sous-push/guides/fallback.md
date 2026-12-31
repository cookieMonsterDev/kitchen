---
title: Fallback
description: Learn through one webhook event that a message did not reach its user or was not opened in time, so that your backend can send an email or a text message.
order: 19
---

Some messages must reach a person. With `fallback_after`, sous-push sends your backend the event `message.fallback` when a message did not arrive or was not opened in time. Your backend can then use another way, such as an email. sous-push itself sends no emails and no text messages.

This is an **optional feature** and is off by default for every app. A request with `fallback_after` then gets `409 feature_off`.

## Turn it on

The event comes through a [webhook](../webhooks/), so the app must have one:

```toml
# SOUS_PUSH_APPS
[shop]
webhook = "main"

[shop.fallback]
```

If the webhook has a list of `events`, `message.fallback` or `message.*` must be in it. Otherwise no event is sent.

Turn on [tracking](../tracking/) or [reports of read messages](../reading-and-clearing/) too. Without them, sous-push cannot learn that somebody opened a message, and you get the event for every message with `fallback_after`.

## Send a message

```sh
curl https://push.example.com/v1/apps/shop/messages \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "title": "Your payment failed",
    "text": "Please check your card.",
    "fallback_after": 3600
  }'
```

`fallback_after` is a number of seconds from 60 to 86400, which is a day. If the user does not open the message within an hour, your backend gets:

```json
{
  "type": "message.fallback",
  "timestamp": "2026-12-29T18:53:25.792Z",
  "data": {
    "app": "shop",
    "id": "msg_01a2c2ef811e76248f25069f99592593",
    "user": "ann",
    "reason": "not_opened"
  }
}
```

Keep the ID of the message with what you need for the other way. The event has neither the content nor the address of a device.

## When the event comes

- **The time begins with the first answer of a provider for the user,** or with the first wait for a provider that has a problem. A message that waits because it is [scheduled](../scheduling/), or because of [quiet hours](../quiet-hours/) or another rule, is not late yet.
- **It comes at once when nothing arrived.** If the message ended for a user and no provider took it for any device, there is nothing to open. `reason` then says why, such as `no_device`, `device_gone` or `expired`.
- **Otherwise it comes when the time is over,** with the reason `not_opened`.
- **It comes once for each user of a message.** This is still true after a restart, or when another node goes on with the work. As with all events, a request can be repeated when its answer was lost, so [ignore an ID that you know](../webhooks/#retries).

## When it does not come

- The user opened or read the message on one device before the time was over.
- The message ended because nothing more is needed: the user was [online](../only-when-needed/), you cancelled the message, a newer one with the same `replace_key` replaced it before it was sent, or the user was erased.

**A message that was accepted keeps its time,** also when a newer one with the same `replace_key` replaced it on the device later. Set `fallback_after` only on messages for which you want another way.

**Opened late:** when the event was sent already, a report that the user opened the message changes nothing. An event that is on its way at that moment can still arrive.

**Erased later:** when you erase a user whose event waits, it can still come until the event [`user.erased`](../../reference/api/#erase-a-user) says that everything is deleted.

An event that waits for its time is in the [list of event batches](../../reference/api/#send-events-again) with `status: waiting`, and in the number of waiting events in the [metrics](../telemetry/#metrics).

Campaigns do not have `fallback_after`.
