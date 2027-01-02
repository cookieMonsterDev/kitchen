---
title: Payload encryption
description: Encrypt notification payloads per device with RFC 8291 so Apple, Google and other push relays cannot read them, or pass through backend-encrypted payloads untouched.
order: 21
---

Push relays operated by Apple, Google, Huawei, and UBports normally see the plaintext title, body, and custom `data` of every notification they carry. Payload encryption hides notification content from those relays so only the recipient's device can read it.

Encryption is an **optional feature** and is off by default for every app. When off, sous-push rejects device encryption keys and `sealed` message payloads with `409 feature_off` naming `apps.<app>.encryption`, and adds zero database queries or CPU overhead to sending.

## Two ways to encrypt

sous-push supports two encryption modes under `[<app>.encryption]`. Choose based on whether you trust your own sous-push server with plaintext content:

| | Server-encrypted (RFC 8291) | Backend-encrypted passthrough (`sealed`) |
| --- | --- | --- |
| Who encrypts | sous-push, once per device | Your backend, before calling sous-push |
| Who sees plaintext | Your backend, sous-push, and the device | Only your backend and the device (never sous-push) |
| Push relays see plaintext | No | No |
| Standard used | RFC 8291 (`aes128gcm`) on all platforms | Any format your backend and app agree on |
| Device registration needs `encryption` keys | Yes (except Web Push / UnifiedPush / KaiOS) | No (your backend manages device keys) |
| Templates, grouping, and campaigns | Supported | Not supported (`422 invalid_request`) |
| Missing key / payload reason | `encryption_key_missing` (when `required = true`) | `sealed_content_missing` |

## Turn encryption on

Add `[<app>.encryption]` to `SOUS_PUSH_APPS` with at least one `neutral_text` fallback string:

```toml
[shop.encryption]
neutral_text = { en = "You have a new message", de = "Du hast eine neue Nachricht" }
required = false
```

- **`neutral_text`** is the non-sensitive placeholder text sent outside the encrypted envelope. If the app cannot decrypt a notification (for example, after a reinstall or keychain reset), the user sees this text instead of raw ciphertext or a blank alert. sous-push matches the device's `language` tag (`de-CH` → `de` → fallback language → `en`).
- **`required`** controls what happens when a delivery cannot be encrypted:
  - `required = false` (default): devices that have not registered an encryption key yet, plus message kinds that cannot be encrypted, are still sent unencrypted so older app versions keep working during a rollout.
  - `required = true`: devices without an encryption key fail with `encryption_key_missing`, and message kinds that cannot be encrypted are skipped with `not_supported`.

## Server-encrypted payloads (RFC 8291)

### 1. Register a device key

Each mobile or desktop installation generates a P-256 ECDH key pair and a 16-byte random authentication secret, stores the private key and auth secret locally (Keychain on Apple, Android Keystore / EncryptedSharedPreferences on Android), and sends the public key and auth secret as unpadded base64url when [registering the device](../../reference/api/#register-a-device):

```json
{
  "platform": "ios",
  "address": { "apns": { "token": "<apns-token>", "environment": "production" } },
  "encryption": {
    "p256dh": "<65-byte uncompressed P-256 public key in base64url>",
    "auth": "<16-byte random secret in base64url>"
  }
}
```

Web Push, UnifiedPush, and KaiOS subscriptions already carry `p256dh` and `auth` inside `address.web_push.keys`. sous-push encrypts Web Push HTTP bodies on the wire with RFC 8291 (`aes128gcm`) or draft-04 (`aesgcm` for KaiOS 2.5) and **never double-encrypts** them.

### 2. How sous-push seals each delivery

When sending a message, sous-push serializes all sensitive fields (`title`, `subtitle`, `text`, `image`, `actions`, `link`, `sound`, `badge`, and `data`) into one UTF-8 JSON object once per language variant, then seals it per device with a fresh ephemeral P-256 key and 16-byte salt using RFC 8291 (`aes128gcm`, single record, `rs = 4096`).

Only four non-sensitive items remain outside `sous_push.sealed`:

- the configured **`neutral_text`** fallback,
- the message **reference and replace ID** (`id`, `replace_id` / `apns-collapse-id`),
- the anonymous **[tracking token](../tracking/)** (`sous_push.token`), when tracking is enabled, and
- pending **[clear IDs](../reading-and-clearing/)** (`sous_push.clear`), when clear everywhere is enabled.

How each provider carries the sealed envelope:

| Provider | Outer delivery form | Where `sous_push.sealed` arrives |
| --- | --- | --- |
| APNs (and FCM for Apple) | `aps.alert.body = neutral_text`, `aps.mutable-content = 1` | `userInfo["sous_push"]["sealed"]` |
| FCM (Android) | Data-only message (no `notification` block) | `JSON.parse(data["sous_push"]).sealed` (`neutral` alongside it) |
| Huawei HMS | Data-only message (`message.data` JSON string) | `JSON.parse(data).sous_push.sealed` |
| HarmonyOS Next | Background message (`push-type: 6`, `payload.extraData`) | `JSON.parse(extraData).sous_push.sealed` |
| Ubuntu Touch | Neutral `data.notification.card.summary` for push-helper | `data.message.sous_push.sealed` |
| Direct WebSocket | JSON frame with `neutral` instead of plaintext fields | `frame.sous_push.sealed` |
| Web Push / UnifiedPush / KaiOS | Already encrypted on the wire by RFC 8291 / `aesgcm` | Entire HTTP body (not double-encrypted) |

### 3. Decrypt in the app

Because the same RFC 8291 format is used everywhere, every client implements the same decryption routine:

- [iOS and macOS `UNNotificationServiceExtension` example](../../clients/ios-and-macos/#encryption)
- [Android `FirebaseMessagingService` example](../../clients/android/#encryption)

## What cannot be encrypted

Three delivery types cannot be wrapped in an RFC 8291 `sous_push.sealed` envelope because the operating system renders or processes them directly without letting app code decrypt an alert body:

- **Live Activities** (Apple renders `content-state` directly in the Dynamic Island and Lock Screen).
- **Silent updates** (`silent: true` background pushes carry no visible alert and do not invoke a Notification Service Extension).
- **Windows WNS toasts** (`wns/toast` XML is parsed directly by Windows; use backend-encrypted passthrough if you want Windows to receive encrypted payloads over `wns/raw`).

With `required = true`, sous-push skips these deliveries with the reason [`not_supported`](../../reference/reasons/). With `required = false`, sous-push sends them unencrypted. [Previews](../stories-and-preview/) run the exact same rule, so a preview always matches real sending.

## Payload size overhead

RFC 8291 (`aes128gcm`) adds **103 bytes** to the plaintext JSON (16-byte salt, 4-byte record size, 1-byte key length, 65-byte ephemeral P-256 public key, 1-byte delimiter, and 16-byte AES-128-GCM tag). Encoding that ciphertext as unpadded base64url expands it by `4/3` before it is placed inside the outer provider envelope.

In practice, on a 4,096-byte provider (APNs, FCM, HMS, HarmonyOS), roughly **2,800 bytes** of plaintext JSON fit after encryption, neutral text, and framing; on Ubuntu Touch (2,048-byte `data` limit), roughly **1,200 bytes** fit.

sous-push checks every enabled provider's limit **including the exact encryption overhead** before accepting a message and rejects oversized requests with `422 payload_too_large` naming the provider, computed size, and limit.

## Backend-encrypted passthrough (`sealed`)

If you do not want sous-push itself to see notification plaintext, encrypt the content for each device in your backend and pass an opaque map of `device_id` → string in `sealed`:

```sh
curl https://push.example.com/v1/apps/shop/messages \
  -H "Authorization: Bearer $API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "sealed": {
      "ann-iphone": "<opaque-ciphertext-for-ann-iphone>",
      "ann-pixel": "<opaque-ciphertext-for-ann-pixel>"
    }
  }'
```

- sous-push **never decodes, inspects, or re-encrypts** values in `sealed`; each string is placed verbatim in `sous_push.sealed` (including inside `wns/raw` on Windows and inside `notification.data.sous_push.sealed` with `mutable: true` on Web Push, where Web Push still adds its standard wire encryption).
- Devices belonging to the recipient that have no entry in `sealed` fail with [`sealed_content_missing`](../../reference/reasons/).
- `sealed` cannot be combined with plaintext content fields (`title`, `subtitle`, `text`, `template`, `data`, `link`, `image`, `actions`, `sound`, `badge`, `silent`), `group`, or campaigns (`422 invalid_request`).
- Each value is checked against the provider's payload size limit before the request is accepted.
