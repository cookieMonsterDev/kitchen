---
title: Campaigns
description: Send one message to a topic, a segment or everyone, choose the speed, look at it before, stop it, and ask why a user got nothing.
order: 9
---

A **campaign** sends one message to many devices. You name an audience instead of users: everyone, a [topic](../topics-and-segments/#topics), a [segment](../topics-and-segments/#segments) or a filter.

A campaign reads its audience in pages and sends it in batches of up to 1,000 devices. Its place is stored, so another node goes on when one crashes. [Urgent messages](../sending/) such as login codes pass it.

## Start a campaign

```sh
curl https://push.example.com/v1/apps/shop/campaigns \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --header "Idempotency-Key: spring-sale-2027" \
  --json '{
    "name": "Spring sale",
    "audience": { "segment": "german-pro" },
    "title": "Spring sale",
    "text": "20% off until Sunday.",
    "category": "news",
    "expires_in": 3600
  }'
```

The answer comes when the campaign is stored:

```json
{ "id": "cmp_01a2c2f022a773149e024342e89e9fa4" }
```

- **Always send an `Idempotency-Key`.** When the answer gets lost and your backend repeats the request, the campaign does not start twice.
- **The filter of a segment is read now.** A later change of the segment changes nothing about this campaign. Who matches the filter is decided when the campaign reads the devices.
- **The content** has the same fields as [a message](../sending/). Only `group`, `only_when_needed` and `fallback_after` do not work in a campaign.

## Speed

`speed` says how many devices a campaign reaches in a minute **with each provider**. The first of these counts:

1. `speed` in the request
2. `speed` in the [configuration](../../reference/configuration/#campaigns) of the app
3. 200,000 with Firebase, and no limit with the others

Google asks to spread a campaign to 1 million devices over 5 minutes, so that is the default there. A Firebase project may send 600,000 messages a minute. With `"speed": 600000`, the same campaign takes less than 2 minutes, but your other messages share this quota.

Each provider has a **part** of the campaign for itself. When one of them is down or asks to slow down, only its part waits.

## Start later

- **`send_at`** starts the campaign at a time.
- **`send_at_local`** starts it at a time on the clock of each device, for example at 9 in the morning. The campaign then has a part for each time zone and provider in which it is that time together. [Scheduling](../scheduling/) has the rules.

`expires_in` counts from the start of a part. What a part has not sent by then expires, for example because the campaign was paused or `speed` is low. With `"expires_in": 0`, each device gets one try, whenever its turn comes.

## Look at it before

Send the same body to `POST /v1/apps/{app}/campaigns/preview`. It goes through the audience, asks the same rules as sending, and sends nothing:

```json
{
  "counts": { "send": 1420, "wait": 0, "fail": 12, "expire": 0, "reasons": { "category_off": 12 } },
  "payloads": [
    {
      "provider": "apns",
      "size": 248,
      "limit": 4096,
      "headers": { "apns-topic": "com.example.shop", "…": "…" },
      "body": { "aps": { "alert": { "title": "Spring sale", "body": "20% off until Sunday." } }, "…": "…" }
    }
  ],
  "parts": [
    { "provider": "apns", "starts_at": "2027-01-05T09:00:00Z", "devices": 902 },
    { "provider": "fcm", "starts_at": "2027-01-05T09:00:00Z", "devices": 530 }
  ],
  "assumptions": [{ "code": "provider_decides", "sentence": "The provider can still refuse a message." }],
  "is_complete": true
}
```

- **`counts`** is what happens to each device at the time when its turn comes, and not now. A device that would get the campaign tomorrow at 9 is in `send`.
- **`payloads`** has one example for each provider and platform.
- **`is_complete`** is `false` when the audience was too large to count in 5 seconds. Then `counts` and `parts` are of its beginning, and `assumptions` says so.

## Pause and cancel

| Request | What happens |
| --- | --- |
| `POST /v1/apps/{app}/campaigns/{id}/pause` | No more devices are read. What a node has in memory already still goes out, which takes about a second |
| `POST /v1/apps/{app}/campaigns/{id}/resume` | The campaign goes on where it stopped. One that had not started yet still waits for its time |
| `POST /v1/apps/{app}/campaigns/{id}/cancel` | The campaign ends. What waits gets the reason `campaign_cancelled` |

After the end of a campaign, all three answer `409 already_finished`.

## Follow it

[`GET /v1/apps/{app}/campaigns/{id}`](../../reference/api/#read-a-campaign) shows the status, the counts, the reasons and each part. `delivered` and `opened` are `null` when they are not known. They are never `0` for that reason.

Your [webhook](../webhooks/#events) gets `campaign.started`, `.paused`, `.resumed`, `.finished` and `.cancelled`, and about every 10 seconds `campaign.progress` while the counts change. A campaign has no `message.*` events for single devices, because a million of them would be a load for your backend.

## Ask why a user got nothing

`GET /v1/apps/{app}/campaigns/{id}/users/{user}` answers for one user. A campaign stores counts and not what happened to each device. So sous-push looks how far the campaign came, and asks the rules again. `certainty` says how sure the answer is:

| `certainty` | Meaning | Examples of `reason` |
| --- | --- | --- |
| `recorded` | It is stored that the campaign has not come to the user | `not_reached_yet`, `campaign_cancelled` |
| `derived` | It follows from facts that have not changed since the start | `not_in_audience`, `registered_later`, `category_off` |
| `unknown` | A fact has changed since then, or the campaign only counted what happened | `changed_since`, `not_recorded`, `no_device`, `records_deleted` |

- **`unknown` is an honest answer.** sous-push does not guess. For example, somebody who left a topic leaves no trace there, so the answer is `not_recorded`.
- **`accepted`** is certain only when the provider accepted the campaign for all devices. When some failed, nobody knows which ones.
- **To know it for each user,** send [messages](../sending/) with up to 1,000 users each. They keep a story for each device.
