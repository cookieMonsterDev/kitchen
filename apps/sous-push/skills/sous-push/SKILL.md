---
name: sous-push
description: >
  Use when an app sends push notifications through sous-push, a self-hosted server backed by SQLite
  or PostgreSQL that manages devices, runs delivery rules, sends directly to Apple (APNs), Google
  (FCM), Web Push (browsers and KaiOS), UnifiedPush, Huawei HMS, HarmonyOS Next, Ubuntu Touch,
  Windows (WNS) and direct WebSocket clients, and explains every delay and failure with previews,
  stories and "why not": sending messages or campaigns, writing mobile or web client code, hosting
  the server, migrating from Firebase, or choosing between the task skills listed in this file.
  Read first, before any other sous-push skill.
metadata:
  purpose: >-
    Entry point for sous-push. States the mental model ("every message can explain itself"), core
    vocabulary and rules every task shares, and routes to the sending, mobile and hosting skills.
  type: core
  library: 'sous-push'
  library_version: '0.1.0'
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/start/introduction.md'
  - 'cookieMonsterDev/kitchen:apps/sous-push/GLOSSARY.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/reference/api.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/reference/reasons.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/stories-and-preview.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/webhooks.md'
---

# sous-push

sous-push is a self-hosted HTTP server backed by SQLite (one node) or PostgreSQL (several nodes)
that stores devices, decides who gets what and when, and sends directly to push providers:

1. An app or web page gets an address from its platform (Apple, Firebase, browser push service,
   UnifiedPush distributor, Huawei, UBports, Microsoft, or direct WebSocket) and registers the
   device through your backend or with a short-lived client token.
2. Your backend sends one JSON request to sous-push naming users, devices, a topic, a segment or
   everyone. sous-push stores the message and answers `202` with its ID.
3. sous-push resolves devices, applies rules (preferences, scheduling, quiet hours, frequency
   limits, grouping, only-when-needed, encryption) and sends to each provider, retrying failures
   until expiry and removing dead addresses.
4. Your backend learns what happened from signed webhooks, or asks the API.

Every call is plain HTTP with JSON. sous-push has no backend or mobile SDK.

## Every message can explain itself

Never guess why a device did or did not get a notification. Three built-in tools share the same
decision logic and stable [reason codes](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/reasons/):

- **Preview (`POST .../preview`):** runs all rules without storing or sending. Returns per-device
  verdicts (`send`, `wait`, `fail`, `expire`), exact provider payloads and sizes, and explicit
  `assumptions`.
- **Story (`GET /v1/apps/{app}/messages/{id}`):** shows the steps of the message and each delivery
  (`queued`, `waiting`, `sent`, `retried`, `accepted`, `failed`, `cancelled`, `expired`, `replaced`,
  `delivered`, `opened`, `read`), with a `reason` (`code`, `sentence`, optional `remedy`) for every
  wait and non-accepted end.
- **Why not (`GET .../messages/{id}/users/{user}` and `GET .../campaigns/{id}/users/{user}`):**
  answers why one user did not get a message or campaign, with `certainty` (`recorded`, `derived`
  or `unknown`). Campaigns store aggregate counts rather than per-device rows, and say `unknown`
  when facts changed or records expired instead of guessing.

Stories and previews never store or expose notification content, device addresses, tokens or keys.

## Task skills

| Need to…                                                                                      | Read                |
| --------------------------------------------------------------------------------------------- | ------------------- |
| Register/erase devices, send messages, topics, segments, campaigns, scheduling, templates     | `sous-push-sending` |
| Use preferences, rich/silent push, Live Activities, quiet hours, limits, grouping, encryption | `sous-push-sending` |
| Use only-when-needed, clear-everywhere, fallback, tracking, previews, stories, webhooks       | `sous-push-sending` |
| Import devices and topics from Firebase                                                       | `sous-push-sending` |
| Write client code for iOS/macOS, Android, UnifiedPush, Web, KaiOS, HarmonyOS, Linux, RN/Flutter | `sous-push-mobile`  |
| Sign client tokens, decrypt RFC 8291 payloads, report delivered/opened/read from apps         | `sous-push-mobile`  |
| Configure `SOUS_PUSH_*` / TOML, providers, optional features, SQLite/PostgreSQL, Docker, OTel | `sous-push-hosting` |

## Vocabulary

Use the terms from [GLOSSARY.md](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/GLOSSARY.md):

- **App / User / Device / Address:** an app is configured in `SOUS_PUSH_APPS`; a user has up to 100
  devices; each device has a stable ID and one address (token, FID, Web Push endpoint, or socket).
- **Message / Delivery / Try / Wait:** one message creates one delivery per device; a delivery can
  have several tries and waits before ending `accepted`, `failed` or `stopped`.
- **Urgency / Lane:** `low`, `normal` or `urgent`. Urgent work uses its own lane through queues,
  connections and rate limits so a campaign cannot delay a login code.
- **Replace key:** backend-chosen key so a newer notification replaces an older one on the device.
- **Optional feature:** off by default per app; adds no queries or background tasks when off, and
  returns `409 feature_off` naming the setting.

## Rules for every task

- **Only your backend holds API keys.** Never put an API key in a mobile app or web page. Apps talk
  only to `/v1/client/*` using short-lived **client tokens** (or signed tracking tokens for
  `/v1/client/track`).
- **Providers still deliver messages, and `accepted` does not mean shown.** Apple, Google, Huawei,
  Microsoft, KaiOS, UBports, browser push services and UnifiedPush distributors still deliver to
  devices. Only direct WebSocket transport (`GET /v1/client/socket`) confirms client receipt
  directly.
- **Exactly-once delivery is impossible.** A crash or timeout between sending and recording can
  repeat a bounded number of messages (up to 8,192 per crashed node). Repeats carry the same
  identifier (`apns-collapse-id`, Android `tag`, Web Push `Topic`, direct `replace_id`) so platforms
  replace instead of duplicating where supported.
- **Send an `Idempotency-Key` on creates.** Retrying a timed-out send, batch, campaign or Live
  Activity call with the same key and exact bytes returns `200` with the original ID (`409
  idempotency_conflict` if the body differs).
- **Decide by `status` and `code`, not `message` or `sentence`.** Ignore unknown fields, reason
  codes and webhook event types.
- **Never log content, addresses, tokens, keys or secrets.**
- **Webhooks arrive at least once, in any order, as batches of 1 to 500 events.** Deduplicate by
  `webhook-id`, verify the raw body with Standard Webhooks, and answer `2xx` within 15 seconds.
- **Unknown JSON fields and query parameters are rejected (`422`),** so typos fail fast. Times are
  RFC 3339 in UTC.

## Common Mistakes

- **CRITICAL — Putting an API key into a mobile app or browser.** Issue short-lived client tokens
  from your backend instead (`sous-push-mobile`).
- **CRITICAL — Treating `accepted` (or `202`) as "the user saw it".** `202` means stored; `accepted`
  means the push service took it. Enable tracking if you need device-reported `delivered`/`opened`,
  and keep critical state in your app as well.
- **HIGH — Calling an optional feature without enabling its config table.** Every optional feature
  returns `409 feature_off` naming the missing TOML table until configured (`sous-push-hosting`).
- **HIGH — Using a mobile SDK or inventing a client wrapper library.** sous-push has no SDK; use the
  short platform snippets directly (`sous-push-mobile`).
- **MEDIUM — Sending bulk announcements with `/messages/batch` instead of a campaign.** Campaigns
  save progress in batches, enforce provider speed limits, support pause/resume/cancel, and never
  delay urgent messages.

## References

- [Introduction](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/introduction/) and [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/getting-started/).
- [Glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/GLOSSARY.md).
- [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/api/), [Reasons](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/reasons/) and [Platforms](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/platforms/).
