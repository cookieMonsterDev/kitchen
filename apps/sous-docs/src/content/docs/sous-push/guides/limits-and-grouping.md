---
title: Frequency limits and grouping
description: Cap how many notifications a user receives in a rolling window, and combine rapid bursts in the same group into one replacing notification.
order: 16
---

Frequency limits and notification grouping protect users from notification fatigue. Both are **optional features** and are off by default for every app. When off, sous-push runs no extra queries; sending a `group` field while grouping is off answers `409 feature_off`.

## Frequency limits

Add one or more `[[<app>.limits]]` entries (up to 20 per app) in `SOUS_PUSH_APPS`:

```toml
[[shop.limits]]
name = "news_day"
category = "news"       # optional; omit to count across all categories
messages = 3
per = "day"             # "hour", "day", or "week"

[[shop.limits]]
name = "all_hour"
messages = 10
per = "hour"
```

### How limits work

- **Rolling window:** each user's window begins at their first message in that limit — never aligned to a calendar hour or day. Once `per` elapses (`hour`, `day`, or `week`), the next message opens a fresh window.
- **Last user rule (Rule 10):** limits are checked after preferences, quiet hours, and grouping. Messages that are skipped (for example `category_off` or `quiet_hours_dropped`), waiting (`scheduled`, `quiet_hours`, or `grouping`), or replaced (`combined`) do not consume quota.
- **Urgent bypass:** messages with `"urgency": "urgent"` always skip frequency limits. Messages with `"silent": true` do too, because nobody sees them.
- **Per user, not per device:** a message or campaign delivered to a user with three devices counts **once** for that user.
- **Crash-safe:** counters track the last message or campaign ID (`last_source`), so retrying the same message after a node crash counts once.
- **Over limit:** deliveries above any matching limit end as `skipped` with reason `limit_reached`.
- **Preview:** `POST /messages/preview` and `POST /campaigns/preview` read the counters without writing to them and predict `limit_reached` identically to real sending.

## Grouping

Add `[<app>.grouping]` to `SOUS_PUSH_APPS` to combine bursts of notifications that belong to the same conversation or thread:

```toml
[shop.grouping]
window = 30             # seconds, 5 to 3600
text = { en = "{{ count }} new messages", de = "{{ count }} neue Nachrichten" }
```

Then include `"group"` on `POST /messages` (or `POST /messages/preview`):

```sh
curl https://push.example.com/v1/apps/shop/messages \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "title": "Chat",
    "text": "Are you free for lunch?",
    "group": "chat-12"
  }'
```

### How grouping works

1. **First message sends at once:** when no window is open for `(user, group)`, the first message (`count = 1`) goes out immediately with its original title and text, tagged with a deterministic collapse/tag identifier derived from `(app, group)`.
2. **Subsequent messages wait and combine:** messages arriving within the open `window` wait with reason `grouping` until the end of the window. Each newer message in the same group replaces the earlier waiting message with reason `combined`.
3. **Summary replaces the notification:** when the window ends, the surviving message goes out with the app's configured `grouping.text` for each device's language (falling back from `de-CH` to `de`, then the app's fallback language or `en`), replacing `{{ count }}` with the total count. Because it carries the same group replace ID (`apns-collapse-id`, Android `tag`, Web Push `Topic`/`tag`), the device replaces the earlier notification instead of stacking a second one.
4. **Consecutive active windows:** if another message arrives during the next window, the count keeps growing across consecutive active windows (for example `"4 new messages"`). Once a full window passes with no messages, the next message starts fresh at `1` and sends immediately.

### Restrictions

- `group` is 1 to 128 bytes without U+0000.
- `group` cannot be combined with `replace_key` or `silent: true` (`422 invalid_request`).
- `group` is only for messages, not campaigns (`422 invalid_request`).
- If `[<app>.grouping]` is not configured, requests with `group` answer `409 feature_off` naming `apps.<app>.grouping`.
