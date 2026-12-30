---
title: Scheduling
description: Schedule messages and campaigns for a fixed UTC moment or each recipient's local time, with daylight saving and time-zone rules.
order: 8
---

A message or campaign can go out immediately, at a fixed moment in time (`send_at`), or at a wall-clock local time for each recipient (`send_at_local`). Set at most one of the two; both are limited to **365 days ahead**.

## Fixed time (`send_at`)

Pass an RFC 3339 timestamp with a UTC offset:

```sh
curl https://push.example.com/v1/apps/shop/messages \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{
    "to": { "user": "ann" },
    "title": "Flash sale starts now",
    "text": "20% off until midnight.",
    "send_at": "2027-01-05T09:00:00Z",
    "expires_in": 3600
  }'
```

- sous-push stores the message without a lease and with `due_at` set to `send_at`. It survives node restarts and is picked up once the clock reaches `send_at`.
- `expires_in` counts from `send_at`, not from when the API accepted the request. In the example above the message expires at `10:00:00Z`.
- Until `send_at`, `GET /messages/{id}` shows status `queued` with a `waiting` step whose reason is `scheduled`.
- `POST /messages/preview` evaluates the exact same scheduling rule and reports `verdict: "wait"` with `reason.code: "scheduled"` and `at` equal to `send_at`.

## Local time (`send_at_local`)

Pass a wall-clock date and time **without** a UTC offset (`YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS`):

```sh
curl https://push.example.com/v1/apps/shop/messages \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{
    "to": { "user": "ann" },
    "title": "Good morning",
    "text": "Your daily summary is ready.",
    "send_at_local": "2027-01-05T09:00",
    "expires_in": 3600
  }'
```

- For a **direct message** to named users, sous-push resolves the local time in the **user's time zone** (the time zone of the user's most recently registered active device) and stores a whole-user wait until that UTC moment.
- For a **campaign**, sous-push groups all IANA time zones that share the same UTC moment into about 40 [parts](../campaigns/#speed) per provider, and matches each device against its own registered time zone.

### Unknown or missing time zones

When a device has no `time_zone`, or its time zone is unknown, sous-push falls back to the app's configured `time_zone` setting (`apps.<app>.time_zone`), and then to `UTC`.

### Daylight saving time

Local times use `Disambiguation::Compatible`:

- **Spring forward (non-existent wall-clock time):** e.g., `02:30` on the night clocks jump from `02:00` to `03:00` moves forward by one hour to `03:30` in the new offset.
- **Fall back (repeated wall-clock time):** e.g., `01:30` on the night clocks repeat `01:00–02:00` is sent on the **first** occurrence (before the offset change).

### Moments that have already passed

When `send_at_local` is evaluated and the target moment has already passed in a recipient's time zone:

- If it passed **less than 1 hour ago**, sous-push sends it **now**.
- If it passed **1 hour ago or earlier**, sous-push schedules it for the **next day** at the same local time.

`POST /messages/preview` runs the same function, so you can see the exact UTC time each recipient will receive the message before sending.

### Travellers during a local-time campaign

In a local-time campaign, each part filters devices by the time zone currently registered on the device when that part runs. If a user travels across time zones and their app re-registers a new time zone while the campaign is in progress, that user can receive the campaign **twice** (once in the earlier zone, then again in the later zone) or **not at all** (if they move from a zone whose part has not run yet into one whose part already finished).

## Cancelling and replacing scheduled messages

- **Cancel:** `POST /v1/apps/{app}/messages/{id}/cancel` cancels a scheduled message (`send_at` or `send_at_local`) before it is sent, ending it with status `cancelled` and reason `cancelled_by_request`.
- **Replace:** A newer message with the same `replace_key` for the same recipient also replaces an older scheduled message. When the older message is replaced (immediately for a waiting `send_at_local` row, or when a scheduled `send_at` message comes due), it ends with status `replaced` and reason `replaced_by_newer` without being sent to the provider.
