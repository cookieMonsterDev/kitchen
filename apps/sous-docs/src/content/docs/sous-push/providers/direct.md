---
title: Direct WebSocket
description: Deliver push notifications directly from sous-push over a persistent WebSocket for Linux mobile, desktop, and standalone apps without a third-party push relay.
order: 9
---

Direct transport delivers messages straight from sous-push to a device over a persistent WebSocket, with no third-party push relay in between. Because your own server talks directly to the device, a confirmed delivery means the client actually received the message—not merely that a relay accepted it.

Direct transport is an optional feature, off by default for each app.

**Consider UnifiedPush first.** On Linux mobile (with KUnifiedPush) and de-Googled Android, UnifiedPush shares one persistent connection across all apps on the phone, which saves battery and lets the OS wake your app only when a message arrives. Use direct WebSocket transport when no push daemon is available—for example on Linux desktops, Mobian stable, Nura (formerly postmarketOS) setups without KUnifiedPush, or standalone Android builds without Google Play Services or UnifiedPush.

## Configure sous-push

```toml
[shop.direct]
ping = 60
```

| Field | Default | Meaning |
| --- | --- | --- |
| `ping` | `60` | WebSocket keepalive `Ping` interval in seconds (10 to 300) |

[Configuration](../../reference/configuration/#direct-connection-appdirect) lists all app settings. Because clients connect directly to sous-push, put a TLS reverse proxy in front of sous-push that forwards HTTP/1.1 `Upgrade: websocket` and `Connection: Upgrade` headers and allows long-lived idle connections.

## Register a device

Register the device with `"address": { "socket": {} }` from your backend or through `/v1/client/devices/{device}`:

```json
{
  "platform": "linux",
  "address": {
    "socket": {}
  }
}
```

Direct devices have no device-supplied push URL, so private-address blocking does not apply to them. Any platform (`linux`, `android`, `windows`, `macos`, `ios`, and so on) can register a `socket` address.

## Connect

Open a WebSocket to `GET /v1/client/socket` with a [client token](../../reference/api/#client-tokens) in `Authorization: Bearer <token>` that:

- includes `"socket"` in its `can` list, and
- names the single device ID in its `device` claim.

```http
GET /v1/client/socket HTTP/1.1
Host: push.example.com
Upgrade: websocket
Connection: Upgrade
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==
Sec-WebSocket-Version: 13
Authorization: Bearer <client-token>
```

Each connection is bound strictly to the `(app, user, device)` in its token: a token without the `socket` scope or without a `device` claim is rejected with `403 forbidden`, and an app without `[<app>.direct]` answers `409 feature_off` naming `apps.<app>.direct`.

Opening a second connection for the same `(app, user, device)` replaces the first cleanly: sous-push closes the older socket (`1000`) and retries any unacknowledged message on the new socket.

## Wire protocol

Direct transport uses UTF-8 JSON text frames only.

### Server to client

Each notification arrives as one JSON text frame:

```json
{
  "id": "msg_01950000000070008000000000000001",
  "replace_id": "2Q4nK1j9xW8rT5vY6uZ0aB",
  "urgency": "normal",
  "category": "messages",
  "title": "New message",
  "subtitle": "Alice",
  "text": "See you at 5",
  "link": "https://chat.example/42",
  "image": "https://cdn.example/avatar.png",
  "actions": [
    { "id": "reply", "title": "Reply", "link": "https://chat.example/42/reply" }
  ],
  "sound": "default",
  "badge": 3,
  "data": { "room": "42" },
  "sous_push": {
    "id": "msg_01950000000070008000000000000001",
    "link": "https://chat.example/42",
    "clear": ["9pL3mN2qR4sT6uV8wX0yZa"],
    "token": "<tracking-token-when-enabled>"
  }
}
```

Optional fields (`category`, `title`, `subtitle`, `text`, `link`, `image`, `actions`, `sound`, `badge`, `silent`, `data`, `clear`, `token`) are omitted when not set. Silent updates include `"silent": true` and carry `data` and any `sous_push.clear` IDs without visible text.

[The preview](../../guides/stories-and-preview/) shows the exact JSON frame that sous-push will send.

### Client to server

After receiving and handling a notification frame, reply with one JSON text frame naming its `id`:

```json
{ "received": "msg_01950000000070008000000000000001" }
```

When sous-push receives this confirmation:

- the delivery finishes as `accepted` **and** records `delivered_at` (with a `delivered` step in its story), because receipt by the client was directly verified;
- if `[<app>.tracking]` is enabled, clients can still report `"opened"` later through `POST /v1/client/track` using `sous_push.token`.

### Timeouts, keepalive and backpressure

- **Acknowledgement timeout:** if the client does not send `{"received": "<id>"}` within **30 seconds**, sous-push closes the socket (`1008`) and parks unacknowledged messages as `device_offline` so they are delivered again when the client reconnects.
- **Keepalive:** sous-push sends a WebSocket `Ping` frame every `ping` seconds (default 60 s). If the client does not respond before the next ping interval, sous-push closes the dead connection.
- **Backpressure:** each socket keeps a small bounded outbound queue (32 frames in flight, 32 queued). If a client stops reading and the buffer fills, sous-push closes the socket and requeues undelivered messages as `device_offline`.
- **Node shutdown:** on `SIGTERM`, sous-push sends a `1001` Close frame to every open socket, cleans up its `socket_connections` rows, and returns unacknowledged work to the queue so another node or the restarted node delivers it when clients reconnect.

## Offline queuing

When a message targets a direct device that is not currently connected on this node, sous-push stores a wait with reason [`device_offline`](../../reference/reasons/) due **one second before the message expires**:

- As soon as the device connects, sous-push immediately claims its waiting messages (urgent first, then in creation order) and delivers them over the WebSocket.
- If the device never connects before expiry, the delivery ends as `expired` with `device_offline` recorded in its story.
- Duplicates are safe: keep track of `id` or `replace_id` on the client so a message delivered again after a crash or timeout replaces the earlier notification instead of duplicating it.

## Scaling across PostgreSQL nodes

- **SQLite (one node):** all sockets live in the single process. No cross-node polling task runs and zero polling queries hit the database.
- **PostgreSQL (several nodes):** each node records its live devices in `socket_connections`. When Node A accepts a message for a device connected to Node B, Node A parks it as `device_offline`. While a node holds at least one open direct WebSocket, a background task polls once per second (joining its own `socket_connections` rows with `waiting`) and claims those deliveries so they arrive within about 1 to 2 seconds. When zero sockets are open on a node—or when `[<app>.direct]` is off—no polling query runs.
- **No cost to other providers:** APNs, FCM, Web Push and other providers never query `socket_connections` and pay zero extra statements even while thousands of direct sockets are open.

## Limits

- **Payload size:** at most **64 KiB** (`65,536` bytes) per serialized JSON frame.
- **Client frames:** at most **1 KiB** (`1,024` bytes) per incoming frame.
- **Connections per node:** up to **10,000** open direct WebSockets per node (requests beyond that receive `503 unavailable`). Per-socket buffers are kept small (4 KiB read and write buffers) so 5,000 idle sockets stay well within the 150 MB server memory target.

## Why WebSocket instead of MQTT

Direct transport uses WebSocket (`GET /v1/client/socket`) rather than an embedded MQTT broker. See [Design decisions](../../internals/design-decisions/#providers) for the reasons.

## Client examples

- [Linux mobile and desktop](../../clients/linux/) — Python WebSocket client forwarding to D-Bus / `libnotify`, plus a `systemd` user service and Flatpak portal notes.
- [Android standalone](../../clients/android/#direct-connection-without-google-play-or-unifiedpush) — foreground service (`specialUse`) and Doze / battery-optimization exemption notes.
