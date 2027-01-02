---
title: Linux mobile and desktop
description: Receive notifications on Nura (postmarketOS), Mobian, PureOS, and Linux desktops over direct WebSocket and forward them to D-Bus or libnotify.
order: 6
---

Linux phones—**Nura (formerly postmarketOS)**, **Mobian**, and **PureOS**—and Linux desktops show notifications through the freedesktop Desktop Notifications D-Bus service (`org.freedesktop.Notifications`, wrapped by `libnotify`).

**Prefer UnifiedPush when available.** KUnifiedPush is packaged for Alpine 3.25 (the base of Nura) and Debian testing/unstable. When a UnifiedPush distributor runs on the device, your app registers with `org.unifiedpush.Distributor2.Register`, receives Web Push notifications through the shared distributor connection, and does not need to stay running in the background. Use the direct WebSocket client below when no UnifiedPush distributor is installed (such as Mobian stable or a standalone desktop).

Before you start, enable `[<app>.direct]` in sous-push and configure `client_secrets` or `client_public_keys` so your backend can issue short-lived client tokens with `can: ["devices", "socket"]` and a stable `device` claim.

## WebSocket to D-Bus / `libnotify` client

The example below registers a `socket` device, opens `GET /v1/client/socket`, shows each notification with `libnotify` (or safely calls `notify-send` as separate argv arguments—never through a shell), tracks `replace_id` to D-Bus numeric notification IDs so replacements and `clear` work, and acknowledges each frame with `{"received": "<id>"}`.

It uses Python 3 with `websockets` and `PyGObject` (`gi.repository.Notify`), falling back to `notify-send` if `libnotify` bindings are absent:

```python
#!/usr/bin/env python3
"""Direct WebSocket push listener for Linux mobile and desktop."""

import asyncio
import html
import json
import os
import random
import subprocess
import urllib.request
import websockets

PUSH_BASE = os.environ["PUSH_SERVER"]          # e.g. https://push.example.com
TOKEN_URL = os.environ["BACKEND_TOKEN_URL"]    # returns a client JWT with can: ["devices", "socket"]
DEVICE_ID = os.environ["DEVICE_ID"]            # stable per-install UUID
APP_NAME = "Chat"

URGENCY_MAP = {"low": 0, "normal": 1, "urgent": 2}
NOTIFY_SEND_URGENCY = {"low": "low", "normal": "normal", "urgent": "critical"}

try:
    import gi
    gi.require_version("Notify", "0.7")
    from gi.repository import Notify
    Notify.init(APP_NAME)
    HAS_LIBNOTIFY = True
except Exception:
    HAS_LIBNOTIFY = False

# D-Bus notification IDs are desktop-assigned integers, so map replace_id -> Notify.Notification.
active_notifications: dict[str, object] = {}


def fetch_client_token() -> str:
    req = urllib.request.Request(TOKEN_URL, method="GET")
    with urllib.request.urlopen(req, timeout=10) as resp:
        return resp.read().decode("utf-8").strip()


def register_device(token: str) -> None:
    payload = json.dumps({
        "platform": "linux",
        "address": {"socket": {}},
    }).encode("utf-8")
    req = urllib.request.Request(
        f"{PUSH_BASE}/v1/client/devices/{DEVICE_ID}",
        data=payload,
        method="PUT",
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        resp.read()


def clear_notifications(replace_ids: list[str]) -> None:
    for rid in replace_ids:
        notif = active_notifications.pop(rid, None)
        if HAS_LIBNOTIFY and notif is not None:
            try:
                notif.close()
            except Exception:
                # CloseNotification returns an empty D-Bus error if already dismissed.
                pass


def show_notification(frame: dict) -> None:
    sous = frame.get("sous_push") or {}
    if sous.get("clear"):
        clear_notifications(sous["clear"])
    if frame.get("silent"):
        return

    title = frame.get("title") or APP_NAME
    parts = [p for p in (frame.get("subtitle"), frame.get("text")) if p]
    body = "\n".join(parts)
    urgency = frame.get("urgency", "normal")
    replace_id = frame.get("replace_id") or frame["id"]

    if HAS_LIBNOTIFY:
        # Escape markup characters when the notification daemon supports body-markup.
        safe_body = html.escape(body)
        notif = active_notifications.get(replace_id)
        if notif is None:
            notif = Notify.Notification.new(title, safe_body)
            active_notifications[replace_id] = notif
        else:
            notif.update(title, safe_body)
        notif.set_urgency(URGENCY_MAP.get(urgency, 1))
        if frame.get("category"):
            notif.set_category(frame["category"])
        notif.show()
    else:
        # Pass untrusted network text strictly as separate argv elements, never via a shell.
        subprocess.run(
            [
                "notify-send",
                "--app-name", APP_NAME,
                "--urgency", NOTIFY_SEND_URGENCY.get(urgency, "normal"),
                "--",
                title,
                body,
            ],
            check=False,
        )


async def run() -> None:
    ws_url = PUSH_BASE.replace("https://", "wss://", 1).replace("http://", "ws://", 1)
    ws_url = f"{ws_url}/v1/client/socket"
    backoff = 2.0

    while True:
        try:
            token = await asyncio.to_thread(fetch_client_token)
            await asyncio.to_thread(register_device, token)
            async with websockets.connect(
                ws_url,
                additional_headers={"Authorization": f"Bearer {token}"},
                ping_interval=None,  # server drives keepalive pings per [app.direct].ping
            ) as ws:
                backoff = 2.0
                async for raw in ws:
                    if not isinstance(raw, str):
                        continue
                    frame = json.loads(raw)
                    msg_id = frame.get("id")
                    if not msg_id:
                        continue
                    show_notification(frame)
                    await ws.send(json.dumps({"received": msg_id}))
        except Exception:
            # Exponential backoff with random jitter so clients do not reconnect together.
            delay = backoff * random.uniform(0.8, 1.2)
            await asyncio.sleep(delay)
            backoff = min(backoff * 2.0, 300.0)


if __name__ == "__main__":
    asyncio.run(run())
```

### Security and desktop notes

- **Never pass message text through a shell.** Always pass `title` and `body` as separate argv elements (as in `subprocess.run([...])`) or call `libnotify` / D-Bus directly.
- **Escape `<`, `>` and `&`** in `body` when the desktop notification server advertises `body-markup`, so remote text cannot inject links or images.
- **Images must be local.** `org.freedesktop.Notifications` only accepts local `file://` paths or icon names in its `image-path` hint; download remote `frame["image"]` URLs to a cache file first if you want to display them.
- **Critical urgency.** Map only `urgency: "urgent"` to D-Bus critical urgency (`2`), because many shells keep critical notifications on screen until dismissed.

## Run as a `systemd` user service

On **Nura**, **Mobian**, **PureOS**, and most Linux desktops, run the listener under the user's graphical session:

```ini
# ~/.config/systemd/user/chat-push.service
[Unit]
Description=Direct push listener for Chat
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=%h/.local/bin/chat-push
Restart=always
RestartSec=5s
RestartSteps=5
RestartMaxDelaySec=5min

[Install]
WantedBy=graphical-session.target
```

Enable and start it:

```sh
systemctl --user daemon-reload
systemctl --user enable --now chat-push.service
```

- **No `network-online.target` in user units.** `network-online.target` is a system unit, so the client must reconnect on its own when the network comes up or the phone wakes from sleep. sous-push holds missed messages as `device_offline` until they expire and delivers them on reconnect.
- **No `loginctl enable-linger` needed.** Without a graphical session there is no notification daemon to show alerts.
- **Non-systemd images (such as Sxmo on OpenRC).** Some Nura images use OpenRC rather than systemd; start the listener from your window manager or session autostart script instead.

## Flatpak apps

Inside a Flatpak sandbox, use the XDG notification portal (`org.freedesktop.portal.Notification`, version 2) instead of calling `org.freedesktop.Notifications` directly (modern `libnotify` uses the portal automatically inside Flatpak):

- `AddNotification(id, notification)` accepts your own string `id` (`frame["replace_id"]`), so you do not need to map desktop numeric IDs, and `RemoveNotification(id)` clears it directly.
- Request background permission with `org.freedesktop.portal.Background.RequestBackground` and include `--share=network` in your Flatpak finish arguments.

See [Not tested with a real device](../../providers/platforms/#not-tested-with-a-real-device) for the verification status of this Linux example.
