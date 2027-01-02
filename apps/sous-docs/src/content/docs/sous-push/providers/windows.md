---
title: Windows (WNS)
description: Configure Windows Push Notification Services (WNS) with Microsoft Entra ID in sous-push for Windows App SDK desktop apps, and handle limits and errors.
order: 8
---

Messages to Windows desktop apps go through Windows Push Notification Services (WNS). Microsoft still delivers every message on Windows, and `accepted` means WNS accepted the request—not that the PC received or showed the notification.

Windows (WNS) is an optional provider, off by default for each app. sous-push targets desktop apps built with the **Windows App SDK** (WinUI 3, WPF, WinForms) using **Microsoft Entra ID** authentication and **toast** and **raw** notifications. The legacy UWP Package SID flow, tile updates and badges are not implemented.

## Set up Microsoft Entra ID

1. In the Azure portal, create a **multi-tenant** app registration in Microsoft Entra ID.
2. Copy the **Directory (tenant) ID** and **Application (client) ID**, and create a **client secret**.
3. Copy the **Object ID** of the Enterprise Application (service principal)—your Windows app passes this ID to `CreateChannelAsync`.
4. Packaged desktop apps also need their Package Family Name (PFN) mapped to the Azure app ID through Microsoft's WNS onboarding process (see Microsoft's Windows App SDK push quickstart).

sous-push exchanges the tenant ID, client ID and client secret for an OAuth 2.0 bearer token at `login.microsoftonline.com` with scope `https://wns.windows.com/.default` lazily on first send. One token is shared across all `*.notify.windows.com` channel hosts for the app and renewed before it expires.

## Configure sous-push

```toml
[shop.wns]
tenant_id = "00000000-0000-0000-0000-000000000000"
client_id = "11111111-1111-1111-1111-111111111111"
client_secret_file = "/run/secrets/wns-secret"
```

`client_secret` takes the secret text directly instead of a file. [Configuration](../../reference/configuration/#windows-wns) lists all settings. The server must reach `login.microsoftonline.com` and `*.notify.windows.com` on port 443 over TLS 1.2 or later using HTTP/1.1.

## Register a device

In your Windows App SDK app (`Microsoft.Windows.PushNotifications`), call `PushNotificationManager.Default().CreateChannelAsync(azureObjectId)` on every startup and send the returned channel URI to your backend or `/v1/client/devices` without modifying its percent-encoding:

```json
{
  "platform": "windows",
  "address": {
    "wns": {
      "channel": "https://wns2-by3p.notify.windows.com/?token=AwYAAAB..."
    }
  }
}
```

- **Host validation.** sous-push validates every channel URI both at registration and before sending: it must use `https://` on port 443, have no userinfo or fragment, and have host `notify.windows.com` or a subdomain of `.notify.windows.com`. Redirects are never followed, and private IP addresses are blocked after DNS resolution. Because your Entra ID bearer token is sent to the channel host, this check prevents leaking credentials to foreign servers.
- **30-day channel lifetime.** WNS channels expire after 30 days. Re-register the channel on every app start (even when unchanged) so sous-push records the fresh registration timestamp used for `410` expiry checks.

## What Microsoft gets

sous-push sends HTTP/1.1 `POST` requests with `Content-Length` (WNS rejects chunked encoding and pipelining) to each device's channel URI.

### Toast notifications (`X-WNS-Type: wns/toast`)

Normal notifications are sent as strictly XML-escaped `ToastGeneric` XML with `Content-Type: text/xml`.

| In the message | At WNS |
| --- | --- |
| `title`, `subtitle`, `text` | up to three `<text>` elements inside `<visual><binding template="ToastGeneric">` |
| `link`, `data` | XML-escaped JSON in `<toast launch="...">` alongside `sous_push` |
| `category` | `<header id="..." title="..." arguments="..."/>` to group notifications in Notification Center |
| `urgency` | `X-WNS-PRIORITY` (`1` urgent, `2` normal, `3` low); `urgent` adds `scenario="urgent"`, `low` mutes audio unless `sound` is set |
| `expires_in` | `X-WNS-TTL` in whole seconds (minimum `1`) |
| `image` | `<image src="https://..."/>` (HTTPS; up to 3 MB, 1 MB on metered connections) |
| `actions` | up to 5 `<action>` elements (`activationType="protocol"` for HTTP(S) links, else `"foreground"`) |
| `sound` | `<audio src="ms-winsoundevent:..."/>`, or `<audio silent="true"/>` for `"none"` / `"silent"` |
| `badge`, `replace_key` | omitted (desktop WNS toasts have no server-side badge or tag replacement) |

### Raw notifications (`X-WNS-Type: wns/raw`)

Messages with `silent: true` are sent as UTF-8 JSON bytes with `Content-Type: application/octet-stream` and `X-WNS-Cache-Policy: cache` (so offline devices receive the latest raw update).

### Encryption limits

Windows renders **toast** notifications directly in the shell without running app code, so **toast XML cannot be end-to-end encrypted**. When end-to-end encryption is needed on Windows, send a **raw** notification (`silent: true`) so your app's background task decrypts the payload and displays the toast locally with `AppNotificationManager`. Microsoft also advises against placing confidential or personal data in unencrypted toast XML.

[The preview](../../guides/stories-and-preview/) shows the exact XML or raw payload and headers without `Authorization` or the channel URI.

## Limits

- **Payload size.** At most **5,000 bytes** for both toast XML and raw payloads. sous-push checks this before sending and refuses larger messages with `payload_too_large`.
- **Offline caching.** WNS keeps at most one toast for an offline device, and only the latest raw notification when `X-WNS-Cache-Policy: cache` is sent.
- **Clearing notifications.** Server-side `DELETE` and `X-WNS-Group` are documented for Windows Phone only and are not sent by sous-push. On desktop, send a raw notification and call `AppNotificationManager.RemoveByTagAndGroupAsync` in your app.
- **Battery Saver.** Windows Battery Saver pauses background push delivery unless the user exempts the app.

## Problems

| Reason | WNS status / header | What to do |
| --- | --- | --- |
| `dropped_by_provider` | `200` `X-WNS-Status: dropped` (or `X-WNS-NotificationStatus: dropped`) | WNS accepted then dropped the notification (for example, device offline or cache disabled). |
| `device_throttled` | `200` or `413` with `X-WNS-Status: channelthrottled` | WNS throttled this channel. sous-push backs off and retries. |
| `credentials_refused` (automatic renewal) | `401` | Entra ID access token expired. sous-push fetches one new token and retries. |
| `credentials_refused` | `403`, or Entra `AADSTS7000215` / `AADSTS7000222` / `AADSTS700016` / `AADSTS90002` | Check `tenant_id`, `client_id`, `client_secret` (and whether the secret expired) and that the channel belongs to the same Azure app. |
| `device_gone` | `404`, or `410` on a channel registered 30+ days ago | Channel is unknown or expired. sous-push removes the device. |
| `address_invalid` | `410` on a channel registered under 30 days ago | Because `410` can also mean a domain block, sous-push **keeps** a young channel and counts it toward `many_invalid_addresses`. |
| `domain_blocked` | `410` with `Domain Blocked` in `X-WNS-Error-Description` | WNS blocked the sending domain. sous-push pauses WNS and raises an alert without deleting devices. |
| `provider_throttled` | `406`, `429`, or `413` with `Retry-After` | WNS throttled the app. sous-push honours `Retry-After` and retries. |
| `payload_too_large` | `413` | Payload exceeds 5,000 bytes. Shorten the text or `data`. |
| `request_refused` | `400`, `405` | Malformed XML or conflicting headers. |
| `provider_unavailable` | `500`, `503` | Temporary WNS failure. sous-push retries with backoff (honouring `Retry-After` if present). |

See [Not tested with a real device](../platforms/#not-tested-with-a-real-device) for what has only been verified against Microsoft documentation and the local simulator.
