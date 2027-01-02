---
name: sous-push-sending
description: >
  Use when a backend talks to sous-push over HTTP: registering or erasing devices, sending direct
  or batch messages with Idempotency-Key, replace_key and urgency, managing topics, segments and
  campaigns, scheduling at UTC or local time, templates, user preferences, rich and silent
  notifications, iOS Live Activities and broadcast channels, quiet hours, frequency limits,
  grouping, only-when-needed status, clear-everywhere read reports, fallback, tracking, RFC 8291
  or backend-sealed encryption, previews, stories, "why not", verifying Standard Webhooks, or
  importing devices and topics from Firebase.
metadata:
  purpose: >-
    Writes backend integrations for sous-push: device lifecycle, message and campaign APIs,
    delivery rules, explanations (preview, story, why-not), webhook handlers and Firebase import.
  type: sub-skill
  library: 'sous-push'
  library_version: '0.1.0'
requires:
  - sous-push
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/reference/api.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/sending.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/stories-and-preview.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/campaigns.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/topics-and-segments.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/scheduling.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/templates.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/preferences.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/rich-notifications.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/live-activities.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/quiet-hours.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/limits-and-grouping.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/only-when-needed.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/reading-and-clearing.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/fallback.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/tracking.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/encryption.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/webhooks.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/moving-from-firebase.md'
---

# sous-push sending

This skill builds on `sous-push`. Read it first for shared rules and vocabulary.

## Setup

Your backend needs the server URL, an API key scoped to the app and permissions it needs, and (if
receiving webhooks) the webhook secret:

```sh
SOUS_PUSH_URL=https://push.example.com
SOUS_PUSH_API_KEY=...
SOUS_PUSH_WEBHOOK_SECRET=whsec_...
```

```ts
export async function sendOrderUpdate(userId: string, orderId: string) {
  const response = await fetch(`${process.env.SOUS_PUSH_URL}/v1/apps/shop/messages`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${process.env.SOUS_PUSH_API_KEY}`,
      'content-type': 'application/json',
      'idempotency-key': `order-${orderId}-shipped`,
    },
    body: JSON.stringify({
      to: { user: userId },
      title: 'Order shipped',
      text: 'It arrives on Tuesday.',
      data: { order: orderId },
      link: `https://shop.example.com/orders/${orderId}`,
      category: 'orders',
      replace_key: `order-${orderId}`,
      urgency: 'normal',
    }),
  });
  if (!response.ok) throw new Error(`sous-push: ${response.status} ${await response.text()}`);
  return (await response.json()) as { id: string }; // 202 new, 200 idempotent repeat
}
```

Percent-encode `{user}` and `{device}` path segments when they can contain `/`, `%` or spaces.

## Core Patterns

### Devices and erasure

- **Register from backend:** `PUT /v1/apps/{app}/users/{user}/devices/{device}` (`201` new, `200`
  updated) or `POST /v1/apps/{app}/users/{user}/devices` (creates a `dev_*` ID). Each registration
  replaces all fields (`platform`, `address`, `language`, `time_zone`, `app_version`, `attributes`,
  optional `encryption` and `replaces`). Send all fields every time.
- **Address ownership:** one address belongs to one device; registering it elsewhere removes it from
  the previous device (`registered_elsewhere`). Each user holds up to 100 devices (oldest removed
  with `too_many_devices`). Addresses are never returned by read endpoints.
- **Remove on sign-out:** `DELETE /v1/apps/{app}/users/{user}/devices/{device}` (`204`).
- **Read:** `GET /v1/apps/{app}/users/{user}` and `GET /v1/apps/{app}/users/{user}/devices/{device}`
  show active and recently removed devices (with `removed.reason`) until retention expires.
- **Erase a user (GDPR):** `DELETE /v1/apps/{app}/users/{user}` answers `202 { "status": "erasing" }`.
  Devices are deleted immediately; message records and queued events are scrubbed asynchronously
  before `user.erased` arrives. Stop issuing client tokens first and do not reuse the user ID until
  `user.erased` arrives.

### Direct and batch sending

- **Single message:** `POST /v1/apps/{app}/messages`. `to` is exactly one of `{ "user" }`,
  `{ "users": [...] }` (1–1,000), `{ "device": { "user", "device" } }`, or `{ "devices": [...] }`
  (1–1,000). Unknown users are not an API error; they record `no_device`.
- **Batch:** `POST /v1/apps/{app}/messages/batch` with `{ "messages": [...] }` (1–1,000 messages,
  at most 10,000 recipients total, all-or-nothing, one `Idempotency-Key`). Prefer one message with
  `users` when content is identical.
- **Idempotency:** `Idempotency-Key` (1–255 visible ASCII chars, valid 24 h per app). Derive it from
  your domain event. Retry with the exact same serialized bytes: `200` on repeat, `409
  idempotency_conflict` if bytes or endpoint differ.
- **Urgency & expiry:** `urgency` is `low`, `normal` (default) or `urgent` (own lane; skips quiet
  hours and frequency limits). `expires_in` is `0` (one try) to `2419200` (28 days).
- **Replace key & cancel:** `replace_key` (1–255 bytes) replaces earlier notifications on the device
  and replaces waiting messages (`replaced_by_newer`). `POST /v1/apps/{app}/messages/{id}/cancel`
  stops waiting deliveries (`409 already_sending` or `already_finished` if too late).
- **Reserved `data` keys:** `aps`, `from`, `message_type`, `gcm`, `sous_push`, and prefixes
  `google` or `gcm.` are rejected (`422`).
- **Traces:** pass a `traceparent` header so sampled traces carry into webhook events.

### Topics, segments and campaigns

- **Topics (stored in sous-push, not Firebase):**
  - Batch subscribe/unsubscribe: `POST /v1/apps/{app}/topics/{topic}/subscriptions` with
    `{ "add": [{ "user", "device"? }], "remove": [...] }` (up to 1,000 total).
  - User-wide shortcuts: `PUT`/`DELETE /v1/apps/{app}/users/{user}/topics/{topic}`, and
    `GET /v1/apps/{app}/users/{user}/topics`.
- **Segments:** `PUT`/`GET`/`DELETE /v1/apps/{app}/segments/{name}` with a `filter` on `platform`,
  `language`, `app_version`, `last_active` and custom `attributes` (max depth 5, max 50 leaves).
  Preview counts with `POST /v1/apps/{app}/audiences/preview` (`"everyone"`, `{ "topic" }`,
  `{ "segment" }` or `{ "filter" }`; checks up to 5 seconds and sets `is_complete`).
- **Campaigns:** `POST /v1/apps/{app}/campaigns` with `audience`, optional `name`, `speed` (devices
  per minute per provider; defaults to app `campaigns.speed`, else 200,000 on FCM and unlimited on
  others), `send_at` or `send_at_local`, and standard content fields. Campaigns cannot use `group`,
  `only_when_needed`, `fallback_after` or `sealed`.
- **Campaign control:** `GET /v1/apps/{app}/campaigns/{id}` (status, counts, `reasons`, `per_minute`,
  `parts`), `POST .../pause`, `.../resume`, `.../cancel`, `POST .../campaigns/preview`.

### Scheduling, templates and preferences

- **Scheduling:** set `send_at` (RFC 3339 UTC, up to 365 days ahead; `expires_in` counts from
  `send_at`) or `send_at_local` (`YYYY-MM-DDTHH:MM[:SS]` without offset, resolved per user/device
  time zone with fallback to `apps.<app>.time_zone` then UTC using `Disambiguation::Compatible` for
  DST transitions). Never set both.
- **Templates (`[<app>.templates]`):** `PUT`/`GET`/`DELETE /v1/apps/{app}/templates/{name}` with
  per-language `{ "title"?, "subtitle"?, "text"? }` (must include `fallback_language`; up to 50
  languages, 64 `{{ var }}` variables). Test with `POST .../templates/{name}/preview`. Send using
  `"template": { "name": "...", "variables": { ... } }` instead of `title`/`subtitle`/`text`.
  Missing variables fail fast with `422 missing_variable`.
- **Preferences (always on):** `GET` and `PATCH /v1/apps/{app}/users/{user}/preferences` with
  `{ "<category>": true | false }` (up to 100 keys). Turning off a `required = true` category gets
  `422 invalid_request`; unknown categories get `422 unknown_category` when the app defines a
  category list.

### Rich, silent and Live Activities

- **Rich fields:** `image` (`https://` URL, max 2,000 bytes), `actions` (up to 3 `{ id, title, link? }`),
  `sound`, `badge` (non-negative int; `0` clears on iOS). Size limits (4,096 bytes APNs/FCM/HMS/HarmonyOS,
  3,993 bytes plaintext Web Push, 2,048 bytes Ubuntu Touch, 5,120 bytes WNS/broadcast Live Activity,
  64 KiB direct WebSocket) are checked before `202` (`422 payload_too_large`).
- **Silent updates:** `"silent": true` with `data` only (cannot combine with visible fields or
  `template`). Sent as background/data pushes on APNs, FCM, HMS, HarmonyOS, Ubuntu Touch, WNS raw
  and direct WebSocket; skipped as `not_supported` on Web Push.
- **Live Activities (`[<app>.live_activities]`):**
  - Start: `POST /v1/apps/{app}/activities` (`to`, `kind`, `name`, `attributes`, `state`, `alert`,
    optional `channel` for iOS 18+ `input-push-channel`, `stale_at`, `urgency`, `expires_in`).
  - Update / End: `POST /v1/apps/{app}/activities/{name}/updates` and `.../end` (with optional
    `dismiss_at`), plus `/preview` variants. Targets a broadcast channel if `{name}` matches one,
    otherwise up to 1,000 devices (`422 too_many_recipients` above 1,000).
  - Broadcast channels: `POST`/`GET`/`DELETE /v1/apps/{app}/activity-channels` (`stores: 0 | 1`;
    `stores: 0` forces `apns-expiration: 0`).
  - APNs `410` deletes only the activity token, never the device. Live Activities cannot be
    encrypted.

### Quiet hours, frequency limits and grouping

- **Quiet hours (`[<app>.quiet_hours]`):** postpones (`quiet_hours`) or drops (`quiet_hours_dropped`)
  non-urgent messages during the user's local night.
- **Frequency limits (`[[<app>.limits]]`):** caps messages per user, category and period (`hour`,
  `day`, `week`), stopping excess with `limit_reached`. `urgency: "urgent"` bypasses both quiet
  hours and frequency limits.
- **Grouping (`[<app>.grouping]`):** set `"group": "<key>"` (1–128 bytes) to hold messages for the
  configured window (`grouping`), combine them (`combined`) into the summary text, and replace the
  previous notification. Cannot combine with `replace_key`, `silent: true` or campaigns.

### Smart delivery: only-when-needed, clear-everywhere, fallback and tracking

- **Only when needed (`[<app>.only_when_needed]`):** send `"only_when_needed": true` (message must
  outlive `wait`). Report presence with `PUT /v1/apps/{app}/users/{user}/status` (`{ "online": true | false }`)
  or point `sous-realtime` webhooks at `POST /v1/apps/{app}/user-status-events`. Online users skip
  with `user_online`.
- **Read and clear (`[<app>.clear_everywhere]`):** `POST /v1/apps/{app}/users/{user}/read` (or
  client `/v1/client/read`) with one of `{ "messages": [...] }`, `{ "replace_key": "..." }` or
  `{ "group": "..." }`. Stops waiting deliveries (`already_read`) on every app; when
  `clear_everywhere` is enabled, attaches up to 20 pending IDs in `sous_push.clear` on the next
  notification and (if `silent_updates = true`) sends a silent update. Always best effort.
- **Fallback (`[<app>.fallback]`):** requires `webhook`. Set `fallback_after` (60–86,400 s). Emits
  `message.fallback` when no device accepts the message or the user does not open/read it in time,
  so your backend can send email or SMS.
- **Tracking (`[<app>.tracking]`):** apps report `delivered`/`opened` via `POST /v1/client/track`.
  Deliveries show `delivered_at`/`opened_at` when reported and `"tracking": "unknown"` when off.
  Campaigns report `null` (not `0`) until tracking is on and reports arrive.

### Payload encryption (`[<app>.encryption]`)

- **Server-encrypted (RFC 8291):** apps register `encryption: { p256dh, auth }`. Send normal fields;
  sous-push seals sensitive fields per device into `sous_push.sealed` with `neutral_text` outside.
  Supports templates, grouping and campaigns. With `required = true`, devices without keys fail
  with `encryption_key_missing`, and Live Activities, silent updates and Windows toasts skip with
  `not_supported`. Size checks include the 103-byte RFC 8291 + base64url overhead.
- **Backend-encrypted passthrough (`sealed`):** send `"sealed": { "<device_id>": "<opaque>" }`
  (up to 1,000 devices) with no plaintext fields, `group` or campaigns. sous-push never inspects or
  re-encrypts it; missing devices fail with `sealed_content_missing`.

### Previews, stories and why-not

- **Preview before sending:** `POST /v1/apps/{app}/messages/preview`, `/campaigns/preview`, and
  `/activities/.../preview`. Same decision engine as real sending; inspect `counts`, `devices`,
  `payloads` (with `size`/`limit`) and `assumptions`.
- **Inspect a message:** `GET /v1/apps/{app}/messages/{id}` (first 100 deliveries + `next_deliveries`
  for `GET .../deliveries`), or list with `GET /v1/apps/{app}/messages?user=...&from=...&to=...`.
- **Support lookup ("why not"):** `GET /v1/apps/{app}/messages/{id}/users/{user}` and
  `GET /v1/apps/{app}/campaigns/{id}/users/{user}`. Check `certainty`: `recorded`, `derived` or
  `unknown` (`records_deleted`, `changed_since`, `not_recorded`).
- **Provider health:** `GET /v1/apps/{app}/providers` shows open connections, pauses and active alerts.

### Webhooks

Every request carries a Standard Webhooks signature over the raw body and a batch of 1–500 events:
`{ "type": "batch", "timestamp": "...", "data": { "events": [...] } }`.

```ts
import { Webhook } from 'standardwebhooks';

const webhook = new Webhook(process.env.SOUS_PUSH_WEBHOOK_SECRET!);

export async function POST(request: Request): Promise<Response> {
  const raw = await request.text();
  let batch: { data: { events: Array<{ type: string; timestamp: string; data: any }> } };
  try {
    batch = webhook.verify(raw, Object.fromEntries(request.headers)) as typeof batch;
  } catch {
    return new Response('invalid signature', { status: 400 });
  }
  const batchId = request.headers.get('webhook-id')!;
  if (!(await markWebhookHandledOnce(batchId))) return new Response(null, { status: 204 });

  for (const event of batch.data.events) {
    switch (event.type) {
      case 'message.fallback':
        await enqueueEmailOrSmsFallback(event.data);
        break;
      case 'provider.alert':
        await notifyOps(event.data);
        break;
      case 'device.removed':
      case 'user.erased':
      case 'message.failed':
      case 'campaign.progress':
      case 'campaign.finished':
        await handleEvent(event);
        break;
    }
  }
  return new Response(null, { status: 204 });
}
```

| Event types | Notes |
| --- | --- |
| `message.failed`, `.expired`, `.cancelled`, `.replaced`, `.skipped` | Final non-accepted message outcomes (`problems` up to 100 + `more_problems`) |
| `message.delayed`, `message.fallback` | Delayed >30 s by provider; or fallback timer fired |
| `message.accepted`, `message.opened` | **Off by default**; opt in via `events` in `SOUS_PUSH_WEBHOOKS` |
| `campaign.started`, `.paused`, `.resumed`, `.finished`, `.cancelled`, `.progress` | `campaign.progress` arrives about every 10 s while counts change |
| `device.removed`, `user.erased` | Address invalidated/replaced/capped; full erasure complete |
| `provider.alert`, `provider.recovered` | Actionable issues (refused credentials, many invalid addresses) |

Failed batches retry with exponential backoff for ~3 days (24 tries). Inspect and redeliver with
`GET /v1/event-batches?status=failed` and `POST /v1/event-batches/{id}/redeliver`.

### Import from Firebase

- Use `sous-push import devices.csv --url https://push.example.com --app shop` (or `POST /v1/apps/{app}/devices/import`,
  up to 1,000 rows per request, JSONL or CSV). Rows require `user`, `platform`, and `token` or `fid`.
- Safe to repeat and resume with `--from-line`: known devices are skipped and never overwrite live
  registrations; invalid rows are reported without stopping the run.
- `--read-topics` (`"read_topics": true`) reads topics via Google's **FCM HTTP v1** API (needs
  **Firebase Cloud Messaging API Admin** role; Google removes the old Instance ID API on
  September 29, 2027). Topics attach to the user, not the temporary `fcm-*` device ID.
- **iOS migration:** imported iOS FCM tokens keep receiving via FCM until the updated app registers
  its APNs token with `"replaces": "<old-fcm-token>"`, preventing duplicate notifications.
- Do not re-import an old file after retention (30 days) or with erased users in it.

### Common API errors

| Status | `code` | Action |
| --- | --- | --- |
| `409` | `feature_off` | Enable the named provider or optional feature table in `SOUS_PUSH_APPS` |
| `409` | `idempotency_conflict` | Reused `Idempotency-Key` with different bytes; use a new key |
| `422` | `payload_too_large`, `missing_variable`, `unknown_category` | Fix request; do not retry blindly |
| `429` | `rate_limited`, `user_rate_limited` | Retry after `Retry-After` seconds |
| `503` | `unavailable` | Retry after `Retry-After` with the same `Idempotency-Key` |

## Common Mistakes

- **CRITICAL — Verifying webhook signatures on re-serialized JSON.** Always verify the exact raw
  request body bytes before `JSON.parse`.
- **CRITICAL — Omitting `replaces` when moving iPhones from Firebase to APNs.** Without `replaces`,
  the user receives every notification twice until the old FCM token dies.
- **HIGH — Polling `GET /messages/{id}` in a tight loop for every send.** Use webhooks for outcomes;
  use `GET /messages/{id}` and `/users/{user}` for debugging, support UIs and recovery.
- **HIGH — Expecting `message.accepted` or `message.opened` by default.** Both are high-volume and
  off until listed in `webhooks.<name>.events`.
- **MEDIUM — Combining incompatible options.** `sealed` cannot be used with plaintext fields,
  `group` or campaigns; `group` cannot be used with `replace_key`, `silent` or campaigns; `send_at`
  and `send_at_local` are mutually exclusive.
- **MEDIUM — Treating campaign `delivered: null` or `opened: null` as zero.** `null` means unknown
  (tracking off or no app reports received yet).

## Completion

- `POST /messages/preview` returns `verdict: "send"` and expected provider payloads before live sends.
- Sending with `Idempotency-Key` returns `202` once and `200` with the same ID on retry.
- `GET /messages/{id}` and `GET /messages/{id}/users/{user}` explain every delivery and reason.
- Webhook endpoint verifies the raw body, handles batches idempotently by `webhook-id`, and answers
  `2xx` within 15 seconds.

## References

- [API reference](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/api/) and [Reasons](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/reasons/).
- [Stories and preview](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/stories-and-preview/), [Campaigns](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/campaigns/), [Encryption](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/encryption/) and [Webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/webhooks/).
- [Moving from Firebase](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/moving-from-firebase/).
