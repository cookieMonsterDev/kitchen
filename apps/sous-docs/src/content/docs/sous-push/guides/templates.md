---
title: Templates
description: Store localized notification texts with simple variable placeholders, preview them per language, and send in each device's language with a fallback.
order: 11
---

Templates let you store message text in multiple languages inside sous-push and pass only the template name and variables when sending a message or campaign.

Templates are an **optional feature** and are off by default for every app. When off, sous-push runs no extra queries and every template endpoint or `template` field on a send request answers `409 feature_off`.

## Turn templates on

Add `[<app>.templates]` to `SOUS_PUSH_APPS` with the app's fallback language:

```toml
[shop.templates]
fallback_language = "en"
```

`fallback_language` must be a valid BCP 47 language tag (such as `en`, `de`, or `de-CH`). Every template stored for the app must include this fallback language.

## Create or update a template

`PUT /v1/apps/{app}/templates/{name}` creates or replaces a template (requires `content:write`):

```sh
curl --request PUT https://push.example.com/v1/apps/shop/templates/order-shipped \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "languages": {
      "en": {
        "title": "Order {{ order_id }} shipped",
        "subtitle": "From {{ shop }}",
        "text": "Arrives in {{ days }} days."
      },
      "de": {
        "title": "Bestellung {{ order_id }} versendet",
        "text": "Kommt in {{ days }} Tagen von {{ shop }}."
      }
    }
  }'
```

The answer includes the bumped `version` and the sorted list of extracted `variables`:

```json
{
  "name": "order-shipped",
  "version": 1,
  "variables": ["days", "order_id", "shop"],
  "languages": {
    "de": {
      "title": "Bestellung {{ order_id }} versendet",
      "text": "Kommt in {{ days }} Tagen von {{ shop }}."
    },
    "en": {
      "title": "Order {{ order_id }} shipped",
      "subtitle": "From {{ shop }}",
      "text": "Arrives in {{ days }} days."
    }
  }
}
```

### Placeholder syntax and limits

Only `{{ name }}` placeholders exist:

- **No logic:** there are no conditions, loops, filters, or HTML escaping. Anything inside `{{ ... }}` other than a simple variable name (`[A-Za-z_][A-Za-z0-9_]*`, 1 to 64 ASCII characters) is rejected with `422 invalid_request`.
- **Single-pass replacement:** variable values are substituted once. Literal `{{` inside a variable value is kept as plain text and is never re-expanded.
- **String or number values:** when sending or previewing, every variable value must be a JSON string or number (at most 4,096 bytes, no U+0000).
- **Limits:** at most **50 languages** per template, at most **64 distinct variables** across all languages, template names of 1 to 64 bytes, and at most 4,096 bytes per `title`, `subtitle`, or `text`. Each language entry needs at least one non-empty text field and a valid BCP 47 tag.

## Preview a template

Before sending, preview how a template renders for a given language and variable set with `POST /v1/apps/{app}/templates/{name}/preview` (`content:read`):

```sh
curl https://push.example.com/v1/apps/shop/templates/order-shipped/preview \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "language": "de-CH",
    "variables": { "order_id": "1042", "days": 2, "shop": "Kitchen" }
  }'
```

```json
{
  "language": "de",
  "title": "Bestellung 1042 versendet",
  "text": "Kommt in 2 Tagen von Kitchen."
}
```

## Send with a template

Pass `template` instead of inline `title`, `subtitle`, or `text` on `POST /messages`, `POST /messages/batch`, `POST /messages/preview`, `POST /campaigns`, or `POST /campaigns/preview`:

```sh
curl https://push.example.com/v1/apps/shop/messages \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "users": ["ann", "bob"] },
    "template": {
      "name": "order-shipped",
      "variables": { "order_id": "1042", "days": 2, "shop": "Kitchen" }
    },
    "category": "orders"
  }'
```

- **Strict variable validation before accept:** if any variable used by the template is missing, the request fails immediately with `422 missing_variable`. Unknown variables or combining `template` with `title`, `subtitle`, `text`, or `silent: true` fail with `422 invalid_request`. An unknown template name returns `404 not_found`.
- **Rendered at accept time:** sous-push renders **all** languages of the template when the message or campaign is accepted and stores the rendered texts with it. Updating or deleting the template later does not change messages that are already queued or waiting, and sending makes zero extra reads to the `templates` table.
- **Size checked across all languages:** sous-push checks payload size against every rendered language before accepting the request, so a longer translation (such as German) never fails later at a provider.

## Language selection

When delivering to each device (and in message or campaign previews), sous-push picks the language in this order:

1. **Exact match** on the device's registered `language` tag (case-insensitive, e.g. `de-CH` matches `de-CH`).
2. **Primary subtag fallback** by stripping trailing subtags (e.g. `de-CH` falls back to `de`).
3. **App fallback language** (`apps.<app>.templates.fallback_language`, e.g. `en`) when the device has no language or an unsupported one.

All devices that resolve to the same language and platform share one prepared provider payload.
