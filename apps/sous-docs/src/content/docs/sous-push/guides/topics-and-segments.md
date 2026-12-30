---
title: Topics and segments
description: Group users into topics, define reusable device filters as segments, and preview audience sizes before sending.
order: 7
---

Topics and segments let you target large groups of users without passing a list of user IDs in every request.

- A **topic** is a named list of users and devices stored inside sous-push (not in Firebase).
- A **segment** is a named filter evaluated against the registered facts of each device (platform, language, app version, last activity, and custom attributes).
- An **audience** is what a campaign or preview targets: `"everyone"`, a topic, a segment, or an inline filter.

## Topics

Subscribe users or specific devices in batches of up to 1,000 entries per call:

```sh
curl https://push.example.com/v1/apps/shop/topics/news/subscriptions \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{
    "add": [
      { "user": "ann" },
      { "user": "bob", "device": "phone" }
    ],
    "remove": [
      { "user": "cat" }
    ]
  }'
```

The answer reports how many rows were inserted and deleted:

```json
{ "added": 2, "removed": 1 }
```

- Omitting `device` subscribes **all devices** of that user, including devices they register later.
- Naming `device` subscribes only that device.
- If a user is subscribed both as a whole and on one of their devices, sous-push deduplicates them so each device appears once.

You can also manage one user's topics directly:

- `GET /v1/apps/{app}/users/{user}/topics` lists all topics the user or their devices belong to.
- `PUT /v1/apps/{app}/users/{user}/topics/{topic}` subscribes the user as a whole (`204`).
- `DELETE /v1/apps/{app}/users/{user}/topics/{topic}` removes all subscriptions of that user for the topic (`204`).

### Subscribing from an app

An app can subscribe or unsubscribe its own user using a [client token](../../reference/api/#client-tokens) whose `can` claim includes `"topics"`:

```sh
curl -X PUT https://push.example.com/v1/client/topics/news \
  -H 'Authorization: Bearer <client-token>'
```

If the token includes a `device` claim, only that device is subscribed or unsubscribed. Without a `device` claim, the subscription applies to the whole user. A client token can never read or change another user's subscriptions.

## Segments

A segment stores a validated filter under a name:

```sh
curl -X PUT https://push.example.com/v1/apps/shop/segments/german-pro \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{
    "filter": {
      "all": [
        { "platform": ["ios", "android"] },
        { "language": "de" },
        { "app_version": { "at_least": "3.2" } },
        { "active_within_days": 30 },
        { "attribute": "plan", "is": "pro" }
      ]
    }
  }'
```

### Filter language

Every filter is a JSON object with a maximum nesting depth of **5** and at most **50** leaf conditions.

| Condition | Example | Meaning |
| --- | --- | --- |
| `all` | `{ "all": [...] }` | Every child condition matches |
| `any` | `{ "any": [...] }` | At least one child condition matches |
| `not` | `{ "not": { ... } }` | Negates the child condition |
| `platform` | `{ "platform": ["ios", "macos"] }` | Device platform is in the list |
| `language` | `{ "language": "de" }` or `["de", "fr"]` | Case-insensitive language tag prefix on subtag boundaries (`"de"` matches `"de"` and `"de-CH"`, not `"del"`) |
| `app_version` | `{ "app_version": { "at_least": "3.2", "below": "4.0" } }` | Numeric version comparison (`at_least`, `at_most`, `above`, `below`, `is`). Devices without a leading number in `app_version` never match |
| `active_within_days` | `{ "active_within_days": 30 }` | Registered within the last N days (1 to 3,650) |
| `inactive_for_days` | `{ "inactive_for_days": 30 }` | Last registered at least N days ago (1 to 3,650) |
| `attribute` | `{ "attribute": "plan", "is": "pro" }` | Custom device attribute: `is`, `in`, `exists`, or numeric bounds (`at_least`, `at_most`, `above`, `below`) |

Missing device fields (`language`, `app_version`, or a missing custom attribute) evaluate to `false` for positive conditions, `true` for `{ "attribute": "...", "exists": false }`, and `true` when wrapped in `not`.

Filters are evaluated in Rust over pages of 5,000 devices read by primary key, so SQLite and PostgreSQL behave identically and query plans never degrade.

## Preview an audience

Count how many registered devices and unique users an audience matches, broken down by provider:

```sh
curl https://push.example.com/v1/apps/shop/audiences/preview \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{ "segment": "german-pro" }'
```

The body can be `"everyone"`, `{ "topic": "news" }`, `{ "segment": "german-pro" }`, or `{ "filter": { ... } }`.

```json
{
  "devices": 1420,
  "users": 1105,
  "by_provider": { "apns": 890, "fcm": 530 },
  "is_complete": true
}
```

Counting stops after 5 seconds if the audience is very large. When that happens, `is_complete` is `false` and the counts reflect the pages scanned within the budget.
