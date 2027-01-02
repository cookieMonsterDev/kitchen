---
title: UnifiedPush
description: Reach de-Googled Android phones (GrapheneOS, CalyxOS, LineageOS, /e/OS) through UnifiedPush distributors such as ntfy or self-hosted push servers.
order: 10
---

UnifiedPush lets Android apps receive push notifications without Google Play Services—on GrapheneOS, CalyxOS, LineageOS, /e/OS, or any device where the user prefers a distributor of their choice such as [ntfy](https://ntfy.sh), Sunup, NextPush, Conversations, or a self-hosted server.

A UnifiedPush application server speaks standard Web Push (RFC 8030, RFC 8291 `aes128gcm`, and RFC 8292 VAPID). sous-push sends to UnifiedPush devices through its ordinary [Web Push](../web-push/) provider, with a few extra rules for third-party push servers:

- **Encryption is always on.** Every UnifiedPush message is encrypted with RFC 8291 (`aes128gcm`) using the device's `p256dh` and `auth` keys, so the distributor cannot read notification content.
- **Any `2xx` answer is accepted.** Standard Web Push services answer `201`, while distributors such as ntfy answer `200` (and some proxies `204`).
- **HTTP `507` is temporary.** ntfy returns `507` (code `50701`) when no subscriber is listening yet. sous-push retries with backoff (and honors `Retry-After`) without removing the device.
- **HTTP/1.1 distributors work alongside HTTP/2.** sous-push negotiates HTTP/2 or HTTP/1.1 over TLS via ALPN.

Distributors still deliver the messages to the phone. As with other push providers, `accepted` means the distributor accepted the encrypted request—not that the device received or showed the notification.

## Configure sous-push

UnifiedPush is optional and off by default. It requires `[<app>.web_push]` so sous-push can sign VAPID headers:

```toml
[shop.web_push]
subject = "mailto:push@shop.example"
private_key_file = "/run/secrets/vapid.pem"
default_link = "https://shop.example"

[shop.unified_push]
confirm = false
known_servers = ["https://ntfy.example.org"]
```

- **`confirm`** (default `false`): when `true`, registering a new or changed UnifiedPush endpoint queues an urgent confirmation push containing a random code in `notification.data.sous_push.confirm`. Regular messages are skipped with `endpoint_not_confirmed` until the app returns that code to [`POST /v1/client/devices/{device}/confirm`](../../reference/api/#confirm-a-device).
- **`known_servers`** (default empty): origins (`https://<host>` or `https://<host>:<port>`) of operator-trusted UnifiedPush distributors. See [Known push servers](#known-push-servers) below.

When `[<app>.unified_push]` is absent, registering an `android` or `linux` device with a `web_push` address—or calling `/v1/client/devices/{device}/confirm`—returns `409 feature_off` naming `apps.<app>.unified_push`.

## Register a UnifiedPush device

Register the endpoint and keys returned by the Android UnifiedPush connector using `"platform": "android"` (or `"linux"` for Linux D-Bus distributors) and `"address": { "web_push": ... }`:

```json
{
  "platform": "android",
  "address": {
    "web_push": {
      "endpoint": "https://ntfy.example.org/up_a1b2c3d4",
      "keys": {
        "p256dh": "<87-char base64url P-256 public key>",
        "auth": "<22-char base64url 16-byte auth secret>"
      },
      "vapid_key": "<87-char base64url VAPID public key>"
    }
  }
}
```

Endpoints must use `https://`, contain no userinfo or fragment, and be at most 1,000 bytes. Non-443 ports (for example `:8443`) are allowed. See the [Android UnifiedPush example](../../clients/android/#unifiedpush-de-googled-android) for complete Kotlin code using `org.unifiedpush.android:connector:3.3.6`.

## Known push servers

Because any device chooses its own UnifiedPush endpoint, sous-push treats unknown third-party push servers carefully: each unknown origin gets at most **16 places** in memory per lane, shares a cap of **192 open stranger origins** per node, and shares a 64-slot DNS lookup pool.

If you run your own distributor (such as a self-hosted ntfy server) or expect many users on a specific server, list its origin in `known_servers`:

```toml
[shop.unified_push]
known_servers = ["https://ntfy.example.org"]
```

Origins in `known_servers`:

- Are **not** held to the 16-place stranger limit and do not compete for the 192 stranger origin slots.
- Open up to 8 connections per origin (helping HTTP/1.1 distributors under load).
- Still obey all SSRF and private-address rules below.

## Security and SSRF protection

UnifiedPush endpoints come from untrusted devices, so sous-push protects your internal network on every registration and every connection:

1. At registration, literal private, loopback, link-local, carrier-grade NAT (`100.64.0.0/10`), multicast, and IPv4-mapped/NAT64 IPv6 addresses are rejected with `422 invalid_request`.
2. Before each connection, sous-push resolves DNS, checks **every** returned IP address, and dials the exact checked IP (preventing DNS rebinding). If any address is non-global, the delivery fails with `endpoint_blocked` without revealing the resolved IP.
3. HTTP redirects (`3xx`) are never followed; they fail with `endpoint_redirected`.

If your self-hosted distributor runs on a private network, explicitly allow its host or CIDR range with [`SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES`](../../reference/configuration/#private-addresses):

```sh
SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES="192.168.1.0/24 ntfy.internal"
```

## Optional endpoint confirmation

Set `confirm = true` under `[<app>.unified_push]` to prevent abusive clients from pointing sous-push at arbitrary third-party URLs:

1. When a UnifiedPush device registers for the first time—or changes its endpoint—sous-push stores the SHA-256 hash of a fresh 256-bit random code and queues an urgent encrypted confirmation push carrying `notification.data.sous_push.confirm`.
2. Until confirmed, regular messages (and previews) skip that device with [`endpoint_not_confirmed`](../../reference/reasons/).
3. The app receives the confirmation push, extracts `sous_push.confirm`, and posts `{"code": "..."}` to `POST /v1/client/devices/{device}/confirm` with its client token.
4. sous-push verifies the hash in constant time (valid for 1 hour), clears the pending confirmation, and answers `204`. Confirmation codes are never stored in plain text or logged.
5. Subsequent app restarts that re-register the **same** endpoint stay confirmed without sending another confirmation push.

## Distributor limits and caveats

- **ntfy:** ignores `TTL`, `Topic`, and `Urgency` headers, and truncates bodies over 4,096 bytes. sous-push keeps encrypted bodies at or below 4,096 bytes. Self-hosted ntfy instances must allow anonymous writes to `up*` topics.
- **Unknown server `404`:** like other unknown Web Push servers, a `404` removes the device only if the same origin accepted a message on this node within the last 10 minutes; otherwise it fails with `endpoint_not_found` so a broken proxy cannot wipe all devices.
- **Not tested with a real device:** see [Platforms — Not tested with a real device](../platforms/#not-tested-with-a-real-device).
