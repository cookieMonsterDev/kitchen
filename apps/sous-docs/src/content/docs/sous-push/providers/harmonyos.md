---
title: HarmonyOS Next
description: Configure Huawei Push Kit v3 for HarmonyOS 5+ devices and signed delivery receipts in sous-push.
order: 6
---

Messages to devices running HarmonyOS 5+ (HarmonyOS Next) go through Huawei's Push Kit v3 API. Huawei still delivers every message on those devices, and `accepted` means Huawei accepted the request—not that the device received or showed the notification.

HarmonyOS Next is an optional provider, off by default for each app. Android devices with HMS Core and HarmonyOS 2–4 use a separate API—see [Huawei HMS](../huawei/). According to Huawei's documentation, HarmonyOS 5+ Push Kit operates only in mainland China (excluding Hong Kong, Macao and Taiwan), except on wearables.

## Set up AppGallery Connect

1. Open [AppGallery Connect](https://developer.huawei.com/consumer/en/service/josp/agc/index.html) and enable **Push Kit** for your HarmonyOS project.
2. Create a **Service Account** key (JSON) for Push Kit. The JSON file contains `project_id`, `key_id`, `private_key` (RSA PKCS#8 PEM) and `sub_account`.
3. Under **Push Kit → Receipt settings**, configure a **V2** delivery receipt callback pointing to `https://<your-sous-push>/v1/apps/<app>/huawei-receipts` (with a commercial CA TLS certificate) and set a callback **user name** and **key**.

Without delivery receipts, Huawei never reports uninstalled apps—its send API returns `80000000` even after an app is uninstalled.

## Configure sous-push

```toml
[shop.harmonyos]
service_account_file = "/run/secrets/harmonyos.json"
category = "MARKETING"

[shop.harmonyos.receipts]
user = "harmony-receipt-user"
key_file = "/run/secrets/huawei-receipt-key"
```

- **`service_account`** takes the JSON text directly instead of a file.
- **`category`** is the default HarmonyOS notification category when a message does not name a documented Huawei category (`MARKETING` by default). Without approved self-classification in AppGallery Connect, Huawei treats every notification as `MARKETING`.
- **`receipts`** enables `POST /v1/apps/{app}/huawei-receipts` and verifies the `X-HUAWEI-CALLBACK-ID` HMAC-SHA256 header. Newer Huawei receipt keys are Base64-encoded and decoded before signing; legacy raw keys are also accepted.
- **`client_id`** is optional and reserved for notification revocation.

[Configuration](../../reference/configuration/#harmonyos) lists all settings. sous-push signs a PS256 JWT locally using the service account key (valid for 1 hour, renewed after 50 minutes) and sends it directly as the bearer token—no login request is needed. The server must reach `push-api.cloud.huawei.com` on port 443 over TLS 1.2 or later.

## Register a device

Register the token returned by `pushService.getToken()` with `platform: "harmonyos"` and a `harmonyos` address:

```json
{
  "platform": "harmonyos",
  "address": { "harmonyos": { "token": "<HarmonyOS push token>" } }
}
```

[HarmonyOS Next apps](../../clients/harmonyos/) has the ArkTS code for getting the token, receiving background messages and reading tap data.

## What Huawei gets

sous-push sends one token per request to `POST /v3/{project_id}/messages:send` with `push-type: 0` for notifications and `push-type: 6` for silent updates.

| In the message | At HarmonyOS Push Kit v3 |
| --- | --- |
| `title` | `payload.notification.title` (falls back to `text` when omitted) |
| `subtitle`, `text` | `payload.notification.body`, in two lines (falls back to `title` when omitted) |
| `category` | `payload.notification.category` if it matches a documented Huawei category (`IM`, `VoIP`, `MISS_CALL`, `SUBSCRIPTION`, `TRAVEL`, `HEALTH`, `WORK`, `ACCOUNT`, `EXPRESS`, `FINANCE`, `DEVICE_REMINDER`, `MAIL`, `MARKETING`), otherwise `apps.<app>.harmonyos.category` |
| `replace_key` | `payload.notification.notifyId` (deterministic integer `0`–`2147483647`) |
| message ID | `payload.notification.appMessageId` (prevents duplicates on crash retry within 24 hours) |
| `link`, `data` | `payload.notification.clickAction` (`actionType: 0`, `data` object with `sous_push` and custom fields) |
| `expires_in` | `pushOptions.ttl` (integer seconds, clamped to 15 days / `1296000`) |
| `badge` | `payload.notification.badge.setNum` (clamped to `99`) |
| `sound` | `payload.notification.sound` (ignored by Huawei for `MARKETING`) |
| `image` | omitted (HarmonyOS 5+ requires `images:verify` with undocumented rules) |
| `actions` | omitted (HarmonyOS 5+ notifications have no action buttons) |
| `silent: true` | `push-type: 6` background message with JSON string `payload.extraData` |

[The preview](../../guides/stories-and-preview/) shows the exact request body and headers without the device token.

## Delivery receipts

Huawei sends delivery outcomes in batches of up to 100 entries to `POST /v1/apps/{app}/huawei-receipts`, signed with `X-HUAWEI-CALLBACK-ID`. See [Huawei receipts](../../reference/api/#huawei-receipts).

- Codes **`2`** (app uninstalled) and **`5`** (token mismatch) remove the device if it has not registered again after the receipt's timestamp, and emit `device.removed`. Duplicate receipts are safe and emit no duplicate events.
- Codes **`6`** (notifications disabled) and **`10`** (inactive 30 days) keep the device because users can re-enable notifications or open the app again.
- Codes **`102`** and **`256`** indicate Huawei frequency control (`provider_quota`).

## Limits

- **Size.** At most 4,096 bytes for the JSON body without `target`. sous-push checks this before sending and refuses larger messages with `payload_too_large`.
- **Marketing cap.** Without approved self-classification, Huawei limits `MARKETING` notifications to 2 per app, device and day (5 for licensed news apps), delivered quietly to the notification panel.
- **Background messages.** Huawei advises at most 2 silent/background messages per hour; the device keeps only the latest one for up to 7 days.
- **Offline queue.** At most 120 notifications are queued for an offline device.

## Problems

| Reason | Huawei code / token reason | What to do |
| --- | --- | --- |
| `credentials_refused` | `80200001`, `80300002`, `80300037`, `noPushTypeRight`, `appinfoError`, `disableSendHuaweiMsgBecauseOfPenalty`, HTTP `404` | Check the service account JSON, that Push Kit is enabled for `project_id`, and whether the app has a Huawei penalty. |
| `credentials_refused` (automatic renewal) | `80200005`, HTTP `401` | JWT expired. sous-push signs a new PS256 JWT and retries. |
| `device_gone` | `tokenFormatError`, `tokenPlatformNotSupport`, or receipt code `2` / `5` | sous-push removes the device (respecting newer registrations for receipts). |
| `address_of_other_app` | `noRight` | Token belongs to another project or predates an upgrade to HarmonyOS 5. Device is kept and counted toward `many_invalid_addresses`. |
| `payload_too_large` | `80300008` | Shorten the text or `data`. |
| `request_refused` | `80100001`, `80100003`, `80100022`, `80100024`, `80300010`, `80300030`, `80300036`, `countryNotSupport` | Invalid parameter, unsupported region, or scenario mismatch. |
| `provider_throttled` | `80300029`, HTTP `503` or `429` | Above QPS or test message rate. sous-push backs off and retries. |
| `provider_unavailable` | `81000001`, HTTP `500`, `502` | Temporary Huawei error. sous-push retries with backoff. |

See [Not tested with a real device](../platforms/#not-tested-with-a-real-device) for what has only been verified against Huawei's documentation and the local simulator.
