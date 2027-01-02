---
title: Ubuntu Touch
description: Configure Ubuntu Touch (UBports) push notifications in sous-push, register app tokens, and handle limits and errors.
order: 7
---

Messages to Ubuntu Touch devices go through the UBports push server (`push.ubports.com`). UBports delivers every message to those devices, and `accepted` means the UBports push server accepted the request—not that the phone received or showed the notification.

Ubuntu Touch is an optional provider, off by default for each app.

## How UBports push works

The UBports push API has **no server credentials** and no signing key. Anyone who knows your `app_id` and a device's push token can send to that device, so treat every Ubuntu Touch token as a secret and never log or expose it.

On the device, your app needs:

1. The `push-notification-client` AppArmor policy group.
2. A QML `PushClient` (from `Lomiri.PushNotifications 0.1`) or a D-Bus call to `com.lomiri.PushNotifications.Register(APP_ID)` to obtain the token.
3. A push helper hook (`push-helper` in `manifest.json`) that turns the incoming `data` JSON into a notification. Because sous-push already formats `data` in the helper's output shape, a minimal helper that copies its input file to its output file is enough.

Register an **app ID without a version** (`package.developer_hook`, such as `shop.example_shop`). Including a version causes the device token to change on every app update.

## Configure sous-push

```toml
[shop.ubuntu_touch]
app_id = "shop.example_shop"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `app_id` | required | Application ID without version (`package.developer_hook`), matching the ID used to request the token on the device |
| `clear_pending` | `false` | When `true`, sends `clear_pending: true` so UBports clears queued messages for the app on that device before queuing the new one |
| `max_connections` | `4` | HTTP/1.1 connections per node to the push server |
| `url` | `https://push.ubports.com` | Override host (without a path) for a self-hosted UBports server or local simulator |

[Configuration](../../reference/configuration/#ubuntu-touch) lists all settings. The server must reach `push.ubports.com` on port 443 over TLS 1.2 or later using HTTP/1.1.

## Register a device

In your QML app, listen for the token and send it to your backend or `/v1/client/devices`:

```qml
import Lomiri.PushNotifications 0.1

PushClient {
    id: pushClient
    appId: "shop.example_shop"
    onTokenChanged: registerWithBackend(pushClient.token)
    onNotificationsChanged: handleMessages(notifications)
    onError: console.log("push error")
    Component.onCompleted: getNotifications()
}
```

Register it with `platform: "ubuntu_touch"` and an `ubuntu_touch` address:

```json
{
  "platform": "ubuntu_touch",
  "address": { "ubuntu_touch": { "token": "<UBports push token>" } }
}
```

## What UBports gets

sous-push sends one HTTP/1.1 `POST /notify` request per device with `Content-Type: application/json` and an explicit `Content-Length` header (UBports rejects chunked bodies with `411`).

| In the message | At UBports |
| --- | --- |
| `title` | `data.notification.card.summary` (falls back to `subtitle` or `text`, because cards without `summary` are not shown) |
| `subtitle`, `text` | `data.notification.card.body` |
| `link` | `data.notification.card.actions` (defaults to `appid://<package>/<hook>/current-user-version` so the card stays tappable) and `data.message.sous_push.link` |
| `data` | fields inside `data.message` alongside `sous_push` |
| `replace_key` | `replace_tag` (replaces a waiting message) and `data.notification.tag` (lets the app remove a visible one) |
| `expires_in` | `expire_on` in RFC 3339 UTC; always set in the future (defaults to 1 day when omitted) |
| `urgency` | `low` omits default sound and vibrate; `normal` and `urgent` set `sound: true` and `vibrate: true` |
| `sound` | `data.notification.sound` (path to an app sound file) |
| `badge` | `data.notification.emblem-counter` (`{ "count", "visible" }`); the app itself must clear it |
| `silent: true` | `data.message` only (no `data.notification` card), with `sous_push.silent: true` |
| `image`, `actions` | omitted (not in the UBports card format) |

`card.persist` and `card.popup` are both set to `true` (UBports defaults both to `false`, which hides the card). [The preview](../../guides/stories-and-preview/) shows the exact JSON body without `token`.

## Limits

- **Payload size.** UBports documentation states 2,048 bytes for `data`, while the public server checks 4,096 bytes for `data` and 6,144 bytes for the whole HTTP body. sous-push enforces the conservative **2,048-byte** limit on `data` (and 6,144 bytes on the full request) and refuses larger messages with `payload_too_large`.
- **Pending queue.** By default UBports keeps up to 100 waiting messages per app and device. When full, it returns `413` with `"error": "too-many-pending"`. Enable `clear_pending = true` only if replacing unseen queued notifications is acceptable for your app.
- **No reliable dead-token detection.** The public UBports server decodes tokens rather than looking up installed devices, so uninstalled apps keep valid tokens. Remove stale Ubuntu Touch devices based on last activity.

## Problems

| Reason | UBports status / `error` | What to do |
| --- | --- | --- |
| `device_gone` | `400` `unknown-token` | Malformed or unknown token. sous-push removes the device. |
| `address_of_other_app` | `401` `unauthorized` | Token does not belong to `app_id`. sous-push keeps the device and counts toward `many_invalid_addresses`. Check `app_id`. |
| `payload_too_large` | `413` `invalid-request` or `400` `invalid-request` ("Data too large") | Shorten the text or `data` to fit within 2,048 bytes. |
| `device_throttled` | `413` `too-many-pending` | The device's pending queue is full. Use `replace_key` or enable `clear_pending = true` if appropriate. |
| `expired` | `400` `invalid-request` ("Past expiration date") | Check server clock synchronization or increase `expires_in`. |
| `request_refused` | `400`, `405`, `411`, `415` `invalid-request` | Malformed request or unsupported field. |
| `provider_throttled` | `429` | Rate limited. sous-push backs off and retries. |
| `provider_unavailable` | `400` `io-error`, `500` `internal`, `503` `unavailable` | Temporary server error. sous-push retries with backoff. |

See [Not tested with a real device](../platforms/#not-tested-with-a-real-device) for what has only been verified against UBports documentation and the local simulator.
