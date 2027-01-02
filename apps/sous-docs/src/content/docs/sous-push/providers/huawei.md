---
title: Huawei HMS
description: Configure Huawei HMS Push Kit v1 in sous-push for Android and HarmonyOS 2–4 devices, and solve common problems.
order: 5
---

Messages to Android devices with Huawei Mobile Services (HMS Core) and phones running HarmonyOS 2–4 go through Huawei's HMS Push Kit v1 API. Huawei still delivers every message on those devices, and `accepted` means Huawei accepted the request—not that the device received or showed the notification.

Huawei HMS is an optional provider, off by default for each app. Devices running HarmonyOS 5+ (HarmonyOS Next) use a separate API—see [HarmonyOS Next](../harmonyos/).

## Set up AppGallery Connect

1. Open [AppGallery Connect](https://developer.huawei.com/consumer/en/service/josp/agc/index.html) and select your project and Android app.
2. Under **Grow → Push Kit**, enable Push Kit for the app.
3. Under **Project settings → General information**, copy the app's **OAuth 2.0 Client ID** and **Client Secret**.

sous-push exchanges the client ID and secret for a bearer access token at `oauth-login.cloud.huawei.com` only when HMS is enabled and a device uses it. One token is shared by all requests for the app and renewed before it expires.

## Configure sous-push

```toml
[shop.hms]
client_id = "100200300"
client_secret_file = "/run/secrets/hms-secret"
```

`client_secret` takes the secret text directly instead of a file. [Configuration](../../reference/configuration/#huawei-hms) lists all settings. The server must reach `push-api.cloud.huawei.com` and `oauth-login.cloud.huawei.com` on port 443 over TLS 1.2 or later.

## Register a device

Register the token returned by `HmsInstanceId.getInstance(context).getToken(appId, "HCM")` with `platform: "android"` (or `"harmonyos"` for HarmonyOS 2–4) and an `hms` address:

```json
{
  "platform": "android",
  "address": { "hms": { "token": "<HMS push token>" } }
}
```

## What Huawei gets

sous-push sends one token per request to `POST /v1/{client_id}/messages:send`.

| In the message | At Huawei HMS |
| --- | --- |
| `title` | `message.android.notification.title` |
| `subtitle`, `text` | `message.android.notification.body`, in two lines |
| `link` | `click_action` (`type: 2` for `https://`, otherwise `type: 3` to open the app) and `sous_push.link` inside `message.data` |
| `data` | fields inside the JSON string `message.data` alongside `sous_push` |
| `category` | `message.android.notification.channel_id` |
| `urgency` | `importance` (`LOW` for `low`, `NORMAL` for `normal` and `urgent`) |
| `replace_key` | `message.android.notification.tag` |
| `expires_in` | `message.android.ttl`, clamped to 15 days (`"1296000s"`) |
| `image` | `message.android.notification.image` (HTTPS URL, under 512 KB) |
| `actions` | up to 3 `buttons` (names truncated to 40 characters) and `sous_push.actions` in `message.data` |
| `sound` | `sound` with `default_sound: false` |
| `badge` | omitted (HMS requires the app's launcher activity `class` name) |
| `silent: true` | data-only message (`message.data` string, `android.urgency: "NORMAL"`, no `notification`) |

[The preview](../../guides/stories-and-preview/) shows the exact request body and headers without the device token.

## Limits

- **Size.** At most 4,096 bytes for `message` without `token`. sous-push checks this before sending and refuses larger messages with `payload_too_large`.
- **Daily limits.** Huawei documents a limit of 3,000 messages per app and device per day, and marketing caps (2 per day, or 5 for licensed news apps) on devices governed by self-classification. A token over its daily cap still returns `80000000` (accepted).
- **OAuth token rate.** Huawei throttles more than 1,000 token requests in 5 minutes; sous-push reuses one token per app and renews it once for all concurrent senders.
- **Uninstalled apps.** Huawei accepts messages for uninstalled apps with `80000000`. Dead tokens are only reported via `80100000` (`illegal_tokens`) or delivery receipts.

## Problems

| Reason | Huawei code / status | What to do |
| --- | --- | --- |
| `credentials_refused` | `80200001`, `80600003`, `80300002`, `80300011`, `80300013`, HTTP `404`, OAuth `1101` | Check `client_id`, `client_secret`, and that Push Kit is enabled in AppGallery Connect. |
| `credentials_refused` (automatic renewal) | `80200003`, `80200005`, HTTP `401` | Access token expired. sous-push fetches a new token once and retries. |
| `device_gone` | `80100000` (token in `illegal_tokens`) | sous-push removes the device. |
| `address_invalid` | `80300007` | All tokens invalid; may indicate wrong app ID or environment. sous-push keeps the device and counts toward `many_invalid_addresses`. |
| `content_refused` | `80100016` | Huawei rejected the content as sensitive. Check the text and category. |
| `payload_too_large` | `80300008` | Shorten the text or `data`. |
| `request_refused` | `80100001`, `80100003`, `80100004`, `80100013`, `80300010` | Bad field, structure, TTL, or collapse key. |
| `provider_throttled` | HTTP `503` or `429` | Traffic control. sous-push backs off and retries (honouring `Retry-After` if present). |
| `provider_unavailable` | `81000001`, HTTP `500`, `502`, OAuth `1203` | Temporary Huawei error. sous-push retries with backoff. |

See [Not tested with a real device](../platforms/#not-tested-with-a-real-device) for what has only been verified against Huawei's documentation and the local simulator.
