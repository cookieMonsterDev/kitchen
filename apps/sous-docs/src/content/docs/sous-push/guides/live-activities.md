---
title: Live Activities
description: Start, update and end iOS Live Activities, and publish to large audiences with Apple broadcast channels.
order: 13
---

Live Activities keep live progress (deliveries, rides, scores, timers) on the Lock Screen and Dynamic Island on iOS and iPadOS. Apple still delivers the updates through APNs (or through FCM for migrated iOS devices via `live_activity_token`), and an accepted push does not guarantee the phone displays it.

Live Activities are an **optional feature**, off by default per app. When the feature is off, all Live Activity endpoints answer `409 feature_off` naming `apps.<app>.live_activities`, and sending ordinary messages runs no extra queries.

## Turn it on

Add an empty `[<app>.live_activities]` table to `SOUS_PUSH_APPS`:

```toml
[shop.live_activities]
```

Your app must also have `[shop.apns]` configured (or `[shop.fcm]` for iOS devices still migrating from Firebase). To use broadcast channels, enable the **Broadcast Push Notifications** capability for your bundle ID in the Apple Developer portal — Xcode cannot enable it.

## How tokens work

ActivityKit tokens are separate from your device push token:

- **Push-to-start token** (iOS 17.2+): one per `ActivityAttributes` type (`kind`), registered before any activity starts via `PUT /v1/client/devices/{device}/activity-start-tokens/{kind}`.
- **Update token** (iOS 16.1+): one per running activity (`name`), registered as soon as ActivityKit creates or rotates it via `PUT /v1/client/devices/{device}/activities/{name}` and removed when the activity ends via `DELETE /v1/client/devices/{device}/activities/{name}`.

Update tokens expire automatically after 12 hours (Apple's 8-hour active limit plus 4 hours on the Lock Screen). When APNs answers `410 Unregistered` or `410 ExpiredToken` for a Live Activity token, sous-push deletes **only that activity token** and never removes the user's device.

See [iOS and macOS apps — Live Activities](../../clients/ios-and-macos/#live-activities) for the Swift code to register both token types.

## Start, update and end an activity

Every start, update and end creates an ordinary message with full stories, retries, webhooks, and preview (`/activities/preview`, `/activities/{name}/updates/preview`, `/activities/{name}/end/preview`).

```sh
# 1. Start a Live Activity on Ann's iOS devices
curl https://push.example.com/v1/apps/shop/activities \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "kind": "DeliveryAttributes",
    "name": "order-1042",
    "attributes": { "orderId": "1042" },
    "state": { "status": "preparing", "etaMinutes": 15 },
    "alert": {
      "title": "Order 1042 started",
      "body": "The kitchen is preparing your order.",
      "sound": "default"
    },
    "stale_at": "2027-01-01T12:00:00Z"
  }'

# 2. Update all devices registered for order-1042 (up to 1,000 devices)
curl https://push.example.com/v1/apps/shop/activities/order-1042/updates \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "state": { "status": "on_the_way", "etaMinutes": 5 }
  }'

# 3. End the activity and remove it from the Lock Screen at dismiss_at
curl https://push.example.com/v1/apps/shop/activities/order-1042/end \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "state": { "status": "delivered", "etaMinutes": 0 },
    "dismiss_at": "2027-01-01T12:30:00Z"
  }'
```

- **Start requires `alert` on real devices:** Apple requires an `alert` object (`title`, `body`, optional `sound` inside `alert`) on `start` pushes.
- **Missing tokens and unsupported devices:** Apple devices without a matching start or update token are skipped with `activity_unknown`. Non-Apple devices (Android, browsers, and other platforms) are skipped with `not_supported`. Both behave identically in preview and real sending.
- **Priority and budget:** `urgency: "low"` sends `apns-priority: 5`, which Apple does not count toward the hourly Live Activity push budget. `normal` and `urgent` send `apns-priority: 10`.
- **Up to 1,000 devices without a channel:** Updating or ending by name targets up to 1,000 registered devices. Beyond 1,000 devices, sous-push answers `422 too_many_recipients` and asks you to use a broadcast channel instead.

## Broadcast channels (iOS 18+)

Use a broadcast channel when many users watch the same live event (a sports match, auction, or flight). Apple allows up to 10,000 channels per app per environment and accepts broadcast payloads up to **5,120 bytes** (versus 4,096 bytes for regular Live Activity pushes — keep `content-state` under 4 KB so ActivityKit can display it on the device).

```sh
# 1. Create a channel at Apple (`stores`: 0 = no storage / higher budget, 1 = keep latest up to 8h)
curl https://push.example.com/v1/apps/shop/activity-channels \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{ "name": "finals-2027", "stores": 0 }'

# 2. Optional: start an activity subscribed to the channel (iOS 18+ only via input-push-channel)
curl https://push.example.com/v1/apps/shop/activities \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "kind": "ScoreAttributes",
    "name": "finals-2027",
    "channel": "finals-2027",
    "attributes": { "match": "Finals" },
    "state": { "score": "0-0" },
    "alert": { "title": "Kickoff", "body": "The match has started." }
  }'

# 3. Publish updates and end to the channel using the same endpoints
curl https://push.example.com/v1/apps/shop/activities/finals-2027/updates \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{ "state": { "score": "1-0" } }'

curl https://push.example.com/v1/apps/shop/activities/finals-2027/end \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{ "state": { "score": "2-1", "final": true } }'

# 4. Delete the channel when the event is over
curl --request DELETE https://push.example.com/v1/apps/shop/activity-channels/finals-2027 \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY"
```

- **Starting cannot use broadcast:** Apple does not allow broadcast pushes to start a Live Activity. Start either on the device with `Activity.request(..., pushType: .channel(channelID))` or remotely via `POST /activities` with `"channel"` (which sets `aps.input-push-channel` and requires **iOS 18 or later**; older iOS versions ignore `input-push-channel`).
- **`stores: 0` requires `apns-expiration: 0`:** sous-push sets `apns-expiration: 0` automatically on every broadcast push to a channel with `stores: 0`.
- **Same stories, retries and preview:** When `{name}` matches a channel in `activity_channels`, `/updates` and `/end` create a message targeting `["", "<name>"]`, so stories, retries, webhooks, and `/updates/preview` work identically to regular messages.

## Limitations

- **No end-to-end encryption:** Apple decodes Live Activity payloads directly inside ActivityKit without running a Notification Service Extension, so Live Activities cannot be encrypted with `[<app>.encryption]`. When `encryption.required = true`, Live Activities are skipped with `not_supported`.
- **macOS:** sous-push does not reject macOS devices for Live Activities, but macOS Live Activity push delivery has not been verified against real Apple servers.
- **Android:** Android Live Updates are local notifications driven by data messages rather than push tokens; send ordinary data messages on Android.
