---
title: Preferences
description: Let users turn notification categories on or off, enforce defaults and required categories, and keep previews and waiting messages consistent.
order: 14
---

Preferences let every user choose which categories of notifications they want to receive. Preferences are **always available** — they are not an optional feature.

## Declare categories

Define categories under `[<app>.categories.<key>]` in `SOUS_PUSH_APPS`:

```toml
[shop.categories.orders]
name = "Orders"

[shop.categories.news]
name = "News"
default = "off"

[shop.categories.security]
name = "Security"
required = true
```

Each category has:

- `name` — optional display name returned by the preferences API (defaults to the category key when omitted).
- `default` — `"on"` (default) or `"off"`. Controls whether users receive messages in this category before they set a preference.
- `required` — `false` by default. Required categories cannot be turned off by users or postponed by quiet hours, and cannot combine `required = true` with `default = "off"`.

When `[<app>.categories]` is configured, send requests and preference updates reject unknown category keys with `422 unknown_category`.

## Read and update preferences

Your backend reads and updates a user's preferences with an API key (`users:read` / `users:write`):

```sh
curl https://push.example.com/v1/apps/shop/users/ann/preferences \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY"
```

```json
{
  "categories": {
    "news": { "name": "News", "is_on": false, "is_required": false },
    "orders": { "name": "Orders", "is_on": true, "is_required": false },
    "security": { "name": "Security", "is_on": true, "is_required": true }
  }
}
```

Turn categories on or off with `PATCH`:

```sh
curl --request PATCH https://push.example.com/v1/apps/shop/users/ann/preferences \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{ "news": true, "orders": false }'
```

Apps can also manage the signed-in user's own preferences directly at `GET` and `PATCH /v1/client/preferences` using a [client token](../../reference/api/#client-tokens) whose `can` claim includes `"preferences"`.

Attempting to set a required category to `false` returns `422 invalid_request`.

## Enforcement and waiting messages

Rule 6 checks preferences before sending a message or campaign:

- If the message has no `category`, or its category is `required = true`, the server skips the `users` table completely — plain and required messages pay zero extra database cost.
- If the user turned the category off (or has not opted in to a `default = "off"` category), delivery ends as `skipped` with reason `category_off`.
- If a user changes a preference while a message is waiting (for example scheduled with `send_at` or postponed by quiet hours), the new preference takes effect when the message is evaluated again.
- Each preference update stores a timestamp so campaign "why not" (`GET /campaigns/{id}/users/{user}`) can tell whether a preference changed after the campaign started (`changed_since`).
- Previews run the exact same rule, so previewing a message or campaign matches real sending.
