---
title: Getting started
description: Run sous-realtime on your computer, connect a client, and send it a first message.
order: 2
---

This needs [Rust](https://rustup.rs), and [Node.js](https://nodejs.org) 22 or newer for the client.

## Start the server

```sh
git clone https://github.com/cookieMonsterDev/kitchen.git
cd kitchen

export SOUS_REALTIME_LISTEN_ADDR=127.0.0.1:8080
export SOUS_REALTIME_ALLOW_ANONYMOUS=true
export SOUS_REALTIME_NAMESPACES='
  [default]
  subscribe = "everyone"
'
export SOUS_REALTIME_API_KEYS="
  [backend]
  secret_sha256 = '$(printf local-secret | openssl dgst -sha256 -r | cut -d' ' -f1)'
"
cargo run -p sous-realtime
```

The first build takes a few minutes. The server is ready when it logs `listening`.

Only programs on your computer reach this server, and all of them can subscribe to every channel. Do not use this configuration anywhere else. [Configuration](../../reference/configuration/) has every setting.

## Connect a client

Any WebSocket client works — Node.js 22+ and browsers have `WebSocket` built in, with no packages to install. Save this as `client.mjs`:

```js
// client.mjs
const ws = new WebSocket("ws://localhost:8080/connection/websocket");

ws.addEventListener("open", () => {
  ws.send(JSON.stringify({ id: 1, connect: {} }));
  ws.send(JSON.stringify({ id: 2, subscribe: { channel: "news" } }));
});

ws.addEventListener("message", (event) => {
  for (const line of String(event.data).split("\n")) {
    if (!line) continue;
    const msg = JSON.parse(line);
    if (Object.keys(msg).length === 0) {
      ws.send("{}"); // answer server ping
    } else if (msg.push?.pub) {
      console.log(msg.push.pub.data);
    }
  }
});
```

Run it with `node client.mjs`. In a browser, also allow the address of your page with `SOUS_REALTIME_ALLOWED_ORIGINS`, such as `http://localhost:3000`. See [Clients](../../guides/clients/) for examples with `ws`, Python `websockets`, Go, SSE and a reusable reconnecting client.

## Publish a message

In a third terminal:

```sh
curl http://localhost:8080/api/publish \
  -H 'X-API-Key: local-secret' \
  -H 'Content-Type: application/json' \
  -d '{"channel":"news","data":{"text":"hello"}}'
```

The answer is `{"result":{}}`, and the client prints `{ text: 'hello' }`.

## Next steps

- Let only your users in, with [tokens](../../guides/authentication/#tokens).
- Decide who may use which [channel](../../guides/channels/#who-may-subscribe), and turn on history and recovery.
