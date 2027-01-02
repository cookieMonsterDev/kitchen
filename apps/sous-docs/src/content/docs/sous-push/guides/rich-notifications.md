---
title: Rich notifications
description: Send images, action buttons, custom sounds, icon badges and silent background updates, mapped to what each platform supports.
order: 12
---

Rich notifications are always available (no optional feature flag required). You pass `image`, `actions`, `sound`, `badge`, or `silent` directly on `POST /messages`, `POST /messages/batch`, `POST /messages/preview`, `POST /campaigns`, and `POST /campaigns/preview`.

sous-push maps every field to what each push provider supports, omits fields a platform cannot display, and skips unsupported delivery types (such as silent updates in browsers) with reason `not_supported`. `POST /messages/preview` runs the exact same mapping so you can inspect what every platform will receive before sending.

## Send a rich notification

```sh
curl https://push.example.com/v1/apps/shop/messages \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "title": "Order 1042 is ready",
    "text": "Pick it up at counter 2.",
    "category": "orders",
    "link": "https://shop.example/orders/1042",
    "image": "https://cdn.shop.example/orders/1042.png",
    "actions": [
      { "id": "open", "title": "View order", "link": "https://shop.example/orders/1042" },
      { "id": "later", "title": "Remind me later" }
    ],
    "sound": "chime.caf",
    "badge": 3
  }'
```

## Platform mapping

| Field | Apple (APNs & FCM iOS) | Android (FCM) | Browsers (Web Push) |
| --- | --- | --- | --- |
| `image` | Sets `aps.mutable-content: 1` and `sous_push.image` (plus `apns.fcm_options.image` via FCM). Requires a Notification Service Extension in the iOS/macOS app to download and attach the image. | Sets `message.notification.image`. Android limits downloaded images to 1 MB. | Sets `notification.image` (shown by Chrome and Edge; ignored by Firefox and Safari). |
| `actions` (max 3) | Sets `aps.category` (from `category`, or `"sous_push"`) and `sous_push.actions`. iOS/macOS displays buttons from the matching `UNNotificationCategory` registered by your app. | Sets `data.sous_push.actions`. FCM has no native action-button field, so Android shows buttons only when your app builds the notification itself. | Sets `notification.actions` with `action`, `title`, and `navigate` (falling back to the notification link). Supported in Chrome, Edge, and Firefox (typically up to 2 buttons); ignored in Safari. |
| `sound` | Sets `aps.sound` (defaults to `"default"` when omitted). | Sets `android.notification.sound`. On Android 8+, the notification channel's sound takes precedence. | **Omitted** — browsers do not support custom notification sounds. |
| `badge` | Sets `aps.badge` (`0` clears the badge). | Sets `android.notification.notification_count` on launchers that support it. | **Omitted** — browsers have no standard numeric push badge field. |
| `silent: true` | `apns-push-type: background`, `apns-priority: 5`, `aps: { "content-available": 1 }` (no `alert`, `sound`, or `badge`). | Data-only message (`android.priority: NORMAL`, no `notification` block), with `sous_push.silent: true`. | **Skipped** (`not_supported`) — browsers require a visible notification for push messages (`userVisibleOnly: true`). |

## Validation rules

- **`image`**: Must be a valid `https://` URL (no embedded credentials, at most 2,000 bytes).
- **`actions`**: At most **3** entries. Each action needs a unique non-blank `id` (1 to 64 bytes), a non-blank `title` (1 to 128 bytes), and an optional complete `link` URL (at most 2,000 bytes).
- **`sound`**: Non-blank text of 1 to 128 bytes (for example `"default"`, `"chime.caf"`, or an Android `res/raw/` resource name).
- **`badge`**: Non-negative 32-bit integer (`0` removes the badge on iOS).
- **`silent: true`**: Cannot be combined with `title`, `subtitle`, `text`, `template`, `image`, `actions`, `sound`, or `badge`. Put application state in `data`.

## Action buttons on Android

FCM's `notification` payload has no field for interactive buttons. sous-push includes your actions in `data.sous_push` as a JSON string:

```json
{
  "id": "msg_...",
  "link": "https://shop.example/orders/1042",
  "actions": [
    { "id": "open", "title": "View order", "link": "https://shop.example/orders/1042" },
    { "id": "later", "title": "Remind me later" }
  ]
}
```

Your `FirebaseMessagingService.onMessageReceived` can read `sous_push.actions` and add `Notification.Action` buttons when building the notification. See [Android apps — Action buttons](../../clients/android/#action-buttons) for complete Kotlin code.

## Silent background updates

A silent update shows nothing and gives data to your app. sous-push also sends them by itself to [clear what the user has read](../reading-and-clearing/), if you turn that on.

```sh
curl https://push.example.com/v1/apps/shop/messages \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "silent": true,
    "data": { "sync": "inbox" }
  }'
```

- **iOS and macOS:** Apple treats background pushes as low priority (`apns-priority: 5` is required even if you pass `urgency: "urgent"`), does not guarantee delivery, and advises sending **no more than two or three per hour**. iOS does not wake an app that the user force-quit; macOS only delivers them while the app is running.
- **Android:** sous-push sends a data-only FCM message with `android.priority: NORMAL` (Google lowers priority for apps that send `HIGH` priority messages without displaying a visible notification). Delivery may wait until the phone leaves Doze.
- **Browsers (Web Push):** Chrome, Edge, and Safari require showing a visible notification for each push (`userVisibleOnly: true`), and Safari revokes permission if a site stays silent. sous-push therefore skips Web Push devices with status `skipped` and reason `not_supported`, in both preview and real sending.
