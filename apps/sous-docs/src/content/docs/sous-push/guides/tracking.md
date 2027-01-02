---
title: Delivery and open tracking
description: Measure delivered and opened notifications per message and campaign with signed tokens, while showing unknown instead of zero when apps do not report.
order: 17
---

Providers only tell sous-push that a message was **accepted** by Apple, Google, or a browser push service — not whether the device actually received or opened it. Delivery and open tracking lets your apps confirm both events with a signed token embedded in each notification.

Tracking is an **optional feature** and is off by default for every app. When off, sous-push attaches no tracking tokens, starts no background tasks, adds no database queries, and reports tracking as `unknown` (or `null` for campaign counts).

## Turn tracking on

Add `[<app>.tracking]` to `SOUS_PUSH_APPS` with a secret key of at least 32 bytes (use `key_file` in production):

```toml
[shop.tracking]
key_file = "/run/secrets/shop-tracking-key"
```

## How signed tracking tokens work

When `[<app>.tracking]` is enabled, sous-push adds a 48-character base64url token to `sous_push.token` inside each notification payload:

- **APNs:** `userInfo["sous_push"]["token"]`
- **FCM (Android):** `JSON.parse(data["sous_push"]).token`
- **FCM (iOS/macOS):** `apns.payload.sous_push.token`
- **Web Push:** `notification.data.sous_push.token`

The token takes 59 bytes of the [size of a message](../../reference/api/#send-a-message). With tracking on, notifications for Apple devices have `mutable-content: 1`, and those for browsers `mutable: true`, so that your code can report them as delivered before they are shown.

Each token encodes 36 bytes: a 1-byte kind/version, the 16-byte message or campaign ID, a 7-byte target tag (a 7-byte hash of `(user_id, device_id)` for a message, or `(part, batch, position)` for a campaign), and a 12-byte truncated HMAC-SHA256 signed with the app's tracking key.

- **No login needed:** `POST /v1/client/track` requires no API key and no client token, so background extensions (such as an iOS Notification Service Extension or a browser service worker) can report events even when no user session is active.
- **Scoped and time-limited:** a token only permits reporting `delivered` and `opened` for that single delivery and expires once the server's [retention period](../../reference/configuration/#retention) has passed.
- **Forged, foreign, or old tokens:** invalid tokens are silently ignored so an expired offline notification never blocks valid events in the same request and unauthenticated callers cannot probe for valid IDs.

## Report events from the app

Send up to 100 events per request to `POST /v1/client/track`:

```sh
curl https://push.example.com/v1/client/track \
  --json '{
    "events": [
      { "token": "<48-char token>", "event": "delivered", "at": "2026-12-29T10:00:05Z" },
      { "token": "<48-char token>", "event": "opened", "at": "2026-12-29T10:00:12Z" }
    ]
  }'
```

- `event` is `"delivered"` or `"opened"`.
- `at` is optional (RFC 3339 UTC timestamp; defaults to the server's current time when omitted).
- **Idempotent:** repeating an event keeps the **first** recorded timestamp and never double-counts a campaign bit or emits duplicate webhooks.
- **Early reports:** if a fast device reports `delivered` or `opened` before the server finishes committing the delivery row, sous-push holds the report briefly and applies it as soon as the delivery row is written.
- **Batched storage:** concurrent tracking reports are group-committed in batches of up to 1,000 events using a fixed number of database statements.

Client code examples are in the platform guides:

- [iOS and macOS tracking](../../clients/ios-and-macos/#tracking)
- [Android tracking](../../clients/android/#tracking)
- [Web service worker tracking](../../clients/web/#tracking)

## Unknown versus zero

sous-push never guesses `0` when tracking data is missing:

- **Tracking off:** `GET /v1/apps/{app}/messages/{id}/deliveries` includes `"tracking": "unknown"`, and `GET /v1/apps/{app}/campaigns/{id}` returns `counts.delivered: null` and `counts.opened: null` without querying `campaign_tracking`.
- **Tracking on, no reports yet:** `delivered_at` and `opened_at` are omitted on deliveries until reported, and campaign `counts.delivered` and `counts.opened` remain `null` until at least one report of that kind arrives. For example, if an app only implements `opened` tracking and never reports `delivered`, `counts.delivered` stays `null` while `counts.opened` shows the exact count.

## Campaign bitsets

Campaigns do not store one delivery row per device. Instead, `campaign_tracking` stores compact `delivered` and `opened` bitsets per `(campaign_id, part, batch)`, created only when a report arrives. Repeated reports OR the same bit idempotently, and `GET /v1/apps/{app}/campaigns/{id}` sums the bit counts on demand. Tracking rows are pruned with their campaign when retention expires.

## Webhook event: `message.opened`

`message.opened` is **off by default** (like `message.accepted`) because busy apps can open millions of notifications. To receive it, name `"message.opened"` or `"message.*"` in your webhook's `events` list in `SOUS_PUSH_WEBHOOKS`:

```toml
[main]
url = "https://shop.example/push-events"
secrets = "whsec_..."
events = ["message.failed", "message.opened"]
```

sous-push emits `message.opened` **once** per delivery, on the first `opened` transition, with `{ "app", "id", "user", "device" }`. Campaigns never emit `message.opened`.
