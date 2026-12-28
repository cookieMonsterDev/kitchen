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

The client uses `centrifuge`, the JavaScript [client SDK](../../reference/compatibility/#sdks) of Centrifugo, whose protocol the server speaks. In a second terminal:

```sh
mkdir client && cd client
npm init -y && npm install centrifuge
```

```js
// client.mjs
import { Centrifuge } from "centrifuge";

const client = new Centrifuge("ws://localhost:8080/connection/websocket");
const news = client.newSubscription("news");
news.on("publication", ({ data }) => console.log(data));
news.subscribe();
client.connect();
```

Run it with `node client.mjs`. In a browser, also allow the address of your page with `SOUS_REALTIME_ALLOWED_ORIGINS`, such as `http://localhost:3000`.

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
