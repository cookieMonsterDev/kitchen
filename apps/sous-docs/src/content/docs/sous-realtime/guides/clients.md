---
title: Clients
description: Connect to sous-realtime with any WebSocket library, HTTP streaming or SSE, using newline-delimited JSON messages.
order: 1
---

Clients connect to sous-realtime with any standard WebSocket library, or over HTTP streaming and Server-Sent Events. No client-specific package is required: the server speaks newline-delimited JSON messages (or Protobuf when the WebSocket subprotocol `centrifuge-protobuf` is requested).

## Endpoints

| Transport | Endpoint | Notes |
| --- | --- | --- |
| WebSocket | `ws://…/connection/websocket` (`wss://` in production) | Full duplex. One or more JSON messages per text frame, separated by `\n` |
| HTTP streaming | `POST /connection/http_stream` | Sends the first message in the request body; receives replies in the response stream |
| Server-Sent Events | `GET /connection/sse?cf_connect=<json>` | Sends only the `connect` command in the query parameter; receives replies as SSE `data:` events |
| Emulation | `POST /emulation` | Sends later commands for HTTP streaming and SSE, with `node`, `session` and `data` |

## Wire format

Every WebSocket text frame holds one or more compact JSON objects separated by newlines (`\n`):

1. **Connect first.** Send a `connect` command with an incrementing `id` before any other command:
   ```json
   {"id": 1, "connect": {"token": "<jwt>"}}
   ```
   Omit `token` when anonymous connections or backend authentication are used.
2. **Read replies and pushes.** A reply carries the `id` of its command (`{"id": 1, "connect": {…}}` or `{"id": 1, "error": {…}}`). Server-initiated messages have no `id` and carry a `push` object (`{"push": {"channel": "news", "pub": {"data": …}}}`).
3. **Answer pings.** The server sends `{}` on its ping interval (25 seconds by default). Reply with `{}` right away, or the server closes the connection with code `3012`.

## Browser and Node.js (`WebSocket`)

Browsers and Node.js 22+ include a global `WebSocket`:

```js
const ws = new WebSocket("ws://localhost:8080/connection/websocket");
let nextId = 1;

ws.addEventListener("open", () => {
  ws.send(JSON.stringify({ id: nextId++, connect: {} }));
  ws.send(JSON.stringify({ id: nextId++, subscribe: { channel: "news" } }));
});

ws.addEventListener("message", (event) => {
  for (const line of String(event.data).split("\n")) {
    if (!line) continue;
    const msg = JSON.parse(line);
    if (Object.keys(msg).length === 0) {
      ws.send("{}"); // answer server ping
    } else if (msg.push?.pub) {
      console.log(msg.push.channel, msg.push.pub.data);
    }
  }
});
```

## Node.js (`ws`)

With the [`ws`](https://github.com/websockets/ws) package (`npm install ws`):

```js
import WebSocket from "ws";

const ws = new WebSocket("ws://localhost:8080/connection/websocket");
let nextId = 1;

ws.on("open", () => {
  ws.send(JSON.stringify({ id: nextId++, connect: { token: process.env.TOKEN } }));
  ws.send(JSON.stringify({ id: nextId++, subscribe: { channel: "chat:room-1" } }));
});

ws.on("message", (raw) => {
  for (const line of raw.toString().split("\n")) {
    if (!line) continue;
    const msg = JSON.parse(line);
    if (Object.keys(msg).length === 0) {
      ws.send("{}");
    } else if (msg.push?.pub) {
      console.log(msg.push.channel, msg.push.pub.data);
    }
  }
});
```

## Python (`websockets`)

With [`websockets`](https://websockets.readthedocs.io/) (`pip install websockets`):

```python
import asyncio
import json
import websockets


async def main():
    url = "ws://localhost:8080/connection/websocket"
    async with websockets.connect(url) as ws:
        await ws.send(json.dumps({"id": 1, "connect": {}}))
        await ws.send(json.dumps({"id": 2, "subscribe": {"channel": "news"}}))

        async for frame in ws:
            for line in frame.splitlines():
                if not line:
                    continue
                msg = json.loads(line)
                if not msg:
                    await ws.send("{}")  # answer server ping
                elif "push" in msg and "pub" in msg["push"]:
                    print(msg["push"]["channel"], msg["push"]["pub"]["data"])


asyncio.run(main())
```

## Go (`coder/websocket`)

With [`github.com/coder/websocket`](https://github.com/coder/websocket):

```go
package main

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"

	"github.com/coder/websocket"
)

func main() {
	ctx := context.Background()
	conn, _, err := websocket.Dial(ctx, "ws://localhost:8080/connection/websocket", nil)
	if err != nil {
		panic(err)
	}
	defer conn.CloseNow()

	_ = conn.Write(ctx, websocket.MessageText, []byte(`{"id":1,"connect":{}}`))
	_ = conn.Write(ctx, websocket.MessageText, []byte(`{"id":2,"subscribe":{"channel":"news"}}`))

	for {
		_, data, err := conn.Read(ctx)
		if err != nil {
			break
		}
		for line := range strings.SplitSeq(string(data), "\n") {
			if line == "" {
				continue
			}
			var msg map[string]any
			if err := json.Unmarshal([]byte(line), &msg); err != nil {
				continue
			}
			if len(msg) == 0 {
				_ = conn.Write(ctx, websocket.MessageText, []byte("{}"))
			} else if push, ok := msg["push"].(map[string]any); ok {
				if pub, ok := push["pub"].(map[string]any); ok {
					fmt.Println(push["channel"], pub["data"])
				}
			}
		}
	}
}
```

## Server-Sent Events (`EventSource` + `fetch`)

When WebSockets are blocked by a network, open an SSE stream with the `connect` command in `cf_connect` and send later commands to `/emulation` using the `node` and `session` from the `connect` reply:

```js
const connectCmd = JSON.stringify({ id: 1, connect: {} });
const stream = new EventSource(
  `https://realtime.example.com/connection/sse?cf_connect=${encodeURIComponent(connectCmd)}`,
);

let session;
let node;
let nextId = 2;

async function send(command) {
  await fetch("https://realtime.example.com/emulation", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ node, session, data: JSON.stringify(command) }),
  });
}

stream.addEventListener("message", async (event) => {
  const msg = JSON.parse(event.data);
  if (Object.keys(msg).length === 0) {
    await send({}); // answer server ping
  } else if (msg.connect) {
    session = msg.connect.session;
    node = msg.connect.node;
    await send({ id: nextId++, subscribe: { channel: "news" } });
  } else if (msg.push?.pub) {
    console.log(msg.push.channel, msg.push.pub.data);
  }
});
```

## Reusable WebSocket client

A production app also needs automatic reconnects, token renewal, request-response matching for `rpc` and `presence`, and [recovery](../channels/#history-and-recovery) of missed messages. This self-contained helper uses only the standard `WebSocket` API (or a custom constructor such as `ws` passed via `options.WebSocket`) and is what the examples in the [Activity](../activity/) and [Status](../status/) guides build on:

```js
function createEmitter() {
  const listeners = new Map();
  return {
    on(event, fn) {
      if (!listeners.has(event)) listeners.set(event, new Set());
      listeners.get(event).add(fn);
    },
    off(event, fn) {
      listeners.get(event)?.delete(fn);
    },
    emit(event, payload) {
      for (const fn of listeners.get(event) ?? []) fn(payload);
    },
  };
}

export function createClient(url, options = {}) {
  const Socket = options.WebSocket ?? globalThis.WebSocket;
  const minDelay = options.minReconnectDelay ?? 200;
  const maxDelay = options.maxReconnectDelay ?? 10000;
  const events = createEmitter();
  const pending = new Map();
  const subscriptions = new Map();

  let ws = null;
  let connected = false;
  let closed = false;
  let nextId = 1;
  let attempt = 0;
  let reconnectTimer;
  let refreshTimer;

  function canReconnect(code) {
    return code !== 1009 && !(code >= 3500 && code < 4000) && !(code >= 4500 && code < 5000);
  }

  function sendCommand(payload) {
    if (!ws || ws.readyState !== Socket.OPEN) {
      return Promise.reject(Object.assign(new Error("not connected"), { code: 0 }));
    }
    const id = nextId++;
    ws.send(JSON.stringify({ id, ...payload }));
    return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
  }

  function scheduleRefresh(ttl) {
    clearTimeout(refreshTimer);
    if (!ttl || !options.getToken) return;
    refreshTimer = setTimeout(async () => {
      try {
        const token = await options.getToken();
        if (!token || !connected) return;
        const reply = await sendCommand({ refresh: { token } });
        if (reply.refresh?.expires) scheduleRefresh(reply.refresh.ttl);
      } catch {
        // The server closes the connection with 3005 if renewal fails.
      }
    }, Math.max(1000, ttl * 800));
  }

  async function sendSubscribe(sub) {
    if (!connected || !sub.active) return;
    clearTimeout(sub.retryTimer);
    clearTimeout(sub.refreshTimer);
    const req = { channel: sub.channel };
    if (sub.data !== undefined) req.data = sub.data;
    if (sub.joinLeave) req.join_leave = true;
    if (sub.epoch) {
      req.recover = true;
      req.epoch = sub.epoch;
      req.offset = sub.offset;
    }
    try {
      if (sub.getToken) {
        const token = await sub.getToken({ channel: sub.channel });
        if (!token) {
          sub.active = false;
          sub.emit("unsubscribed", { code: 1, reason: "unauthorized" });
          return;
        }
        req.token = token;
      }
      if (!connected || !sub.active) return;
      const reply = await sendCommand({ subscribe: req });
      const res = reply.subscribe ?? {};
      if (res.epoch) {
        sub.epoch = res.epoch;
        sub.offset = res.offset ?? 0;
      }
      sub.emit("subscribed", { channel: sub.channel, ...res });
      for (const pub of res.publications ?? []) {
        if (pub.offset) sub.offset = pub.offset;
        sub.emit("publication", { channel: sub.channel, ...pub });
      }
      if (res.expires && res.ttl && sub.getToken) {
        sub.refreshTimer = setTimeout(async () => {
          try {
            const token = await sub.getToken({ channel: sub.channel });
            if (token && connected && sub.active) {
              await sendCommand({ sub_refresh: { channel: sub.channel, token } });
            }
          } catch {
            // The server ends the subscription with 2501 if renewal fails.
          }
        }, Math.max(1000, res.ttl * 800));
      }
    } catch (err) {
      if (!sub.active) return;
      if (err.code === 100 || err.code === 109 || err.code === 111 || err.temporary) {
        sub.retryTimer = setTimeout(() => sendSubscribe(sub), 200);
      } else if (err.code !== 0) {
        sub.active = false;
        sub.emit("unsubscribed", { code: err.code ?? 0, reason: err.message ?? "" });
      }
    }
  }

  function handleMessage(raw) {
    for (const line of String(raw).split("\n")) {
      if (!line) continue;
      const msg = JSON.parse(line);
      if (Object.keys(msg).length === 0) {
        if (ws?.readyState === Socket.OPEN) ws.send("{}");
        continue;
      }
      if (msg.id) {
        const entry = pending.get(msg.id);
        pending.delete(msg.id);
        if (!entry) continue;
        if (msg.error) {
          entry.reject(Object.assign(new Error(msg.error.message), msg.error));
        } else {
          entry.resolve(msg);
        }
        continue;
      }
      if (!msg.push) continue;
      const { channel } = msg.push;
      const sub = subscriptions.get(channel);
      if (msg.push.pub) {
        if (sub && msg.push.pub.offset) sub.offset = msg.push.pub.offset;
        (sub ?? events).emit("publication", { channel, ...msg.push.pub });
      } else if (msg.push.join) {
        (sub ?? events).emit("join", { channel, info: msg.push.join.info });
      } else if (msg.push.leave) {
        (sub ?? events).emit("leave", { channel, info: msg.push.leave.info });
      } else if (msg.push.subscribe) {
        events.emit("subscribed", { channel, ...msg.push.subscribe });
      } else if (msg.push.unsubscribe) {
        const info = { channel, ...msg.push.unsubscribe };
        if (sub) {
          sub.emit("unsubscribed", info);
          if (sub.active && (info.code === 2500 || info.code === 2501)) {
            sub.emit("subscribing", info);
            sendSubscribe(sub);
          } else {
            sub.active = false;
          }
        } else {
          events.emit("unsubscribed", info);
        }
      }
    }
  }

  function scheduleReconnect() {
    if (closed) return;
    const delay = Math.min(maxDelay, minDelay * 2 ** attempt);
    attempt += 1;
    reconnectTimer = setTimeout(open, delay * (0.5 + Math.random() * 0.5));
  }

  async function open() {
    if (closed) return;
    events.emit("connecting");
    let token = options.token;
    if (!token && options.getToken) {
      try {
        token = await options.getToken();
        if (!token) {
          closed = true;
          events.emit("disconnected", { code: 1, reason: "unauthorized" });
          return;
        }
      } catch (err) {
        if (err?.unauthorized) {
          closed = true;
          events.emit("disconnected", { code: 1, reason: "unauthorized" });
        } else {
          scheduleReconnect();
        }
        return;
      }
    }
    if (closed) return;

    const socket = new Socket(url);
    ws = socket;

    socket.addEventListener("open", async () => {
      if (ws !== socket) return;
      const req = {};
      if (token) req.token = token;
      if (options.data !== undefined) req.data = options.data;
      if (options.headers) req.headers = options.headers;
      try {
        const reply = await sendCommand({ connect: req });
        if (ws !== socket) return;
        connected = true;
        attempt = 0;
        const info = reply.connect ?? {};
        if (info.expires) scheduleRefresh(info.ttl);
        events.emit("connected", info);
        for (const [channel, res] of Object.entries(info.subs ?? {})) {
          events.emit("subscribed", { channel, ...res });
          for (const pub of res.publications ?? []) {
            events.emit("publication", { channel, ...pub });
          }
        }
        for (const sub of subscriptions.values()) {
          if (sub.active) sendSubscribe(sub);
        }
      } catch (err) {
        if (err.code === 103) closed = true;
        socket.close();
      }
    });

    socket.addEventListener("message", (event) => {
      if (ws === socket) handleMessage(event.data);
    });

    socket.addEventListener("error", () => {
      // The close event handles reconnects.
    });

    socket.addEventListener("close", (event) => {
      if (ws !== socket) return;
      ws = null;
      connected = false;
      clearTimeout(refreshTimer);
      for (const entry of pending.values()) {
        entry.reject(Object.assign(new Error("connection closed"), { code: 0 }));
      }
      pending.clear();
      const willReconnect = !closed && canReconnect(event.code);
      for (const sub of subscriptions.values()) {
        clearTimeout(sub.retryTimer);
        clearTimeout(sub.refreshTimer);
        if (sub.active) sub.emit(willReconnect ? "subscribing" : "unsubscribed", { code: event.code });
      }
      if (willReconnect) {
        scheduleReconnect();
      } else {
        closed = true;
        events.emit("disconnected", { code: event.code, reason: event.reason });
      }
    });
  }

  return {
    on: events.on,
    off: events.off,
    connect() {
      closed = false;
      open();
    },
    close() {
      closed = true;
      clearTimeout(reconnectTimer);
      clearTimeout(refreshTimer);
      ws?.close();
    },
    channel(name) {
      return subscriptions.get(name);
    },
    subscribe(channel, subOptions = {}) {
      let sub = subscriptions.get(channel);
      if (!sub) {
        const emitter = createEmitter();
        sub = {
          channel,
          active: false,
          data: subOptions.data,
          getToken: subOptions.getToken,
          joinLeave: subOptions.joinLeave,
          epoch: "",
          offset: 0,
          on: emitter.on,
          off: emitter.off,
          emit: emitter.emit,
          setData(data) {
            sub.data = data;
          },
          subscribe() {
            sub.active = true;
            sendSubscribe(sub);
          },
          unsubscribe() {
            sub.active = false;
            sub.epoch = "";
            sub.offset = 0;
            clearTimeout(sub.retryTimer);
            clearTimeout(sub.refreshTimer);
            if (connected) sendCommand({ unsubscribe: { channel } }).catch(() => {});
          },
          presence: () => sendCommand({ presence: { channel } }).then((r) => r.presence),
          presenceStats: () => sendCommand({ presence_stats: { channel } }).then((r) => r.presence_stats),
          history: (params = {}) => sendCommand({ history: { channel, ...params } }).then((r) => r.history),
        };
        subscriptions.set(channel, sub);
      }
      sub.subscribe();
      return sub;
    },
    publish(channel, data) {
      return sendCommand({ publish: { channel, data } }).then((r) => r.publish);
    },
    rpc(method, data) {
      return sendCommand({ rpc: { method, data } }).then((r) => r.rpc);
    },
  };
}
```

## Commands

Every command is a JSON object with a positive integer `id` and one command field:

| Command | Request fields | Reply fields |
| --- | --- | --- |
| `connect` | `token`, `data`, `headers`, `subs`, `name`, `version` (all optional) | `client`, `version`, `expires`, `ttl`, `data`, `subs`, `ping`, `pong`, `session`, `node` |
| `subscribe` | `channel`, and optionally `token`, `data`, `recover`, `epoch`, `offset`, `join_leave` | `expires`, `ttl`, `recoverable`, `epoch`, `offset`, `positioned`, `recovered`, `was_recovering`, `publications`, `data` |
| `unsubscribe` | `channel` | `{}` |
| `publish` | `channel`, `data` | `{}` |
| `presence` | `channel` | `presence` (map of client ID to `{ user, client, conn_info, chan_info }`) |
| `presence_stats` | `channel` | `num_clients`, `num_users` |
| `history` | `channel`, and optionally `limit`, `since: { offset, epoch }`, `reverse` | `publications`, `epoch`, `offset` |
| `rpc` | `method`, and optionally `data` | `data` |
| `refresh` | `token` | `expires`, `ttl` |
| `sub_refresh` | `channel`, `token` | `expires`, `ttl` |
| `{}` (no `id`) | Empty object, sent in reply to a server `{}` ping | — |

## Server pushes

Server-initiated messages have no `id` and carry a `push` object with `channel` (when about a channel) and one of:

| Field | Meaning |
| --- | --- |
| `pub` | A publication: `{ data, info?, offset?, tags? }` |
| `join`, `leave` | A client joined or left the channel: `{ info }` |
| `subscribe` | The server subscribed the client to `channel`: `{ recoverable?, epoch?, offset?, positioned?, data? }` |
| `unsubscribe` | The server ended the subscription: `{ code, reason }`. Resubscribe after `2500` or `2501`, not after `2000` |
| `disconnect` | The server is closing the connection (used on transports without a WebSocket close frame): `{ code, reason }` |
| `refresh` | Updated expiry for a connection renewed by the backend: `{ expires, ttl }` |

See [API](../../reference/api/#errors) for every error and disconnect code.
