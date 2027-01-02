---
title: Quiet hours
description: Postpone or drop non-urgent notifications during each user's night, across daylight saving changes and multi-zone campaigns.
order: 15
---

Quiet hours stop non-urgent notifications from waking users at night. Quiet hours are an **optional feature** and are off by default for every app. When off, sous-push adds no extra work or queries to sending.

## Turn quiet hours on

Add `[<app>.quiet_hours]` to `SOUS_PUSH_APPS`:

```toml
[shop.quiet_hours]
from = "22:00"
to = "07:00"
then = "postpone"      # or "drop"
categories = ["news"]  # optional; default is all non-required categories
```

- `from` and `to` are 24-hour wall-clock times (`HH:MM`). Both overnight ranges (`22:00` to `07:00`) and same-day ranges (`13:00` to `15:00`) work. If `from == to`, quiet hours never apply.
- `then` is `"postpone"` (default) or `"drop"`:
  - `"postpone"` waits until the end of the quiet window with reason `quiet_hours`. If the end of the window is at or after the message's expiry, the message ends immediately as `expired` instead of waiting.
  - `"drop"` stops delivery immediately as `skipped` with reason `quiet_hours_dropped`.
- `categories` restricts quiet hours to the listed categories. When omitted, quiet hours apply to every non-required category (and messages without a category).

## Exceptions

- **Urgent messages** (`"urgency": "urgent"`) always skip quiet hours.
- **Required categories** (`required = true`) always skip quiet hours.
- **Silent messages** (`"silent": true`) always skip quiet hours, because they wake nobody.

## Time zones and daylight saving time

- For direct messages, sous-push uses the time zone of the user's most recently registered device, falling back to `apps.<app>.time_zone`, then `UTC`.
- For campaigns, sous-push uses each device's own time zone, falling back to `apps.<app>.time_zone`, then `UTC`.
- Boundary times are resolved with `Disambiguation::Compatible`: on a spring-forward night, a skipped clock time moves forward; on a fall-back night, a repeated clock time resolves to its first occurrence, so a message is never delayed twice.

## Campaigns during quiet hours

When a campaign batch hits quiet hours with `then = "postpone"`, sous-push does **not** create one waiting row per user. Instead, it groups postponed recipients in the batch by their exact morning wake-up timestamp and stores **one delayed campaign batch per distinct wake-up time** inside the same database transaction.

A campaign across six time zones creates at most six postponed batches per original batch. The campaign stays `running` until all postponed batches finish, cancelling the campaign cancels any unstarted postponed batches, and erasing a user removes them from postponed batches cleanly.

## Preview

`POST /messages/preview` and `POST /campaigns/preview` call the exact same quiet hours rule as real sending, showing `quiet_hours` waits (with the exact wake-up time) or `quiet_hours_dropped` skips.
