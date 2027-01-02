---
title: KaiOS
description: Deliver Web Push notifications to KaiOS 3/4 (aes128gcm) and KaiOS 2.5 (aesgcm) feature phones through KaiOS push servers.
order: 11
---

KaiOS feature phones use the W3C Push API and Service Workers, backed by KaiOS's own push servers (such as `push.kaiostech.com:8443` and JioPhone endpoints). sous-push delivers to KaiOS through its [Web Push](../web-push/) provider and adds draft-04 `aesgcm` encryption for KaiOS 2.5 devices.

**KaiOS still delivers the messages**, and `accepted` means the KaiOS push server accepted the request—not that the phone received or displayed it. **Delivery to a real KaiOS device or KaiOS push server has not been tested**; see [Not tested with a real device](../platforms/#not-tested-with-a-real-device).

## KaiOS versions and encryption

| KaiOS version | Gecko engine | `aes128gcm` (RFC 8291) | `aesgcm` (draft-04) | Registration `encoding` |
| --- | --- | --- | --- | --- |
| KaiOS 3.0 and 4.0 | Gecko 84 / 123 | yes | yes | omit (defaults to `aes128gcm`) or `"aes128gcm"` |
| KaiOS 2.5 (and 2.6) | Gecko 48 | **no** | yes | `"aesgcm"` |

KaiOS 2.5's Gecko 48 engine cannot decrypt RFC 8291 (`aes128gcm`) payloads: the push server accepts the message, and the phone silently drops it. Registering a KaiOS 2.5 device with `"encoding": "aesgcm"` makes sous-push encrypt using draft-ietf-webpush-encryption-04 (`Content-Encoding: aesgcm`, `Encryption: salt=...`, `Crypto-Key: dh=...`) with standard RFC 8292 VAPID authorization.

If your app cannot reliably tell KaiOS 2.5 from 3.0+, registering with `"encoding": "aesgcm"` works across all KaiOS versions because Gecko 84 and 123 still support `aesgcm`.

## Configure sous-push

KaiOS is optional and off by default. It requires `[<app>.web_push]`:

```toml
[shop.web_push]
subject = "mailto:push@shop.example"
private_key_file = "/run/secrets/vapid.pem"
default_link = "https://shop.example"

[shop.kaios]
```

When `[<app>.kaios]` is absent, registering a device with `"platform": "kaios"` or `"encoding": "aesgcm"` fails with `409 feature_off` naming `apps.<app>.kaios`.

## Register a KaiOS device

```json
{
  "platform": "kaios",
  "address": {
    "web_push": {
      "endpoint": "https://push.kaiostech.com:8443/wpush/v2/...",
      "keys": {
        "p256dh": "<87-char base64url P-256 public key>",
        "auth": "<22-char base64url 16-byte auth secret>"
      },
      "encoding": "aesgcm"
    }
  }
}
```

- KaiOS endpoints commonly use port `8443`. sous-push allows non-443 HTTPS ports while still blocking all private, loopback, link-local, and reserved IP addresses (at registration and after DNS lookup).
- For KaiOS 3.0 and 4.0, omit `"encoding"` (or pass `"aes128gcm"`).
- See the [KaiOS Service Worker example](../../clients/web/#kaios) for Gecko 48-compatible JavaScript and `manifest.webapp` permissions.

## Errors and limits

- **Payload size:** sous-push enforces the 3,993-byte plaintext limit so encrypted bodies stay within 4,096 bytes for both `aes128gcm` and `aesgcm`.
- **TTL:** capped at 28 days (`2,419,200` seconds).
- **`401` or timeout from KaiOS push servers:** KaiOS controls whether third-party servers may reach its push infrastructure. A `401` fails with `credentials_refused` and a timeout fails with `no_answer`; neither removes the device, and the exact reason appears in the message story.
- **VAPID format:** sous-push sends standard RFC 8292 `Authorization: vapid t=..., k=...` headers for both `aes128gcm` and `aesgcm`.
