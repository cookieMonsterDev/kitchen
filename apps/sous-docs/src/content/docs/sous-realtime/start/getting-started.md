---
title: Getting started
description: Run sous-realtime on your computer, connect a client, and send it a first message.
order: 2
---

This needs [Rust](https://rustup.rs).

## Start the server

```sh
git clone https://github.com/cookieMonsterDev/kitchen.git
cd kitchen

export SOUS_REALTIME_ALLOW_ANONYMOUS=true
export SOUS_REALTIME_NAMESPACES='
  [default]
  allow_subscribe_for_client = true
  allow_subscribe_for_anonymous = true
'
export SOUS_REALTIME_API_KEYS="
  [backend]
  secret_sha256 = '$(printf local-secret | openssl dgst -sha256 -r | cut -d' ' -f1)'
"
cargo run -p sous-realtime
```

Anybody who reaches this server can subscribe to every channel, so use this configuration only on your computer. [Configuration](../../reference/configuration/) has every setting.

## Connect a client

Clients speak JSON over WebSocket. With any WebSocket client, such as [websocat](https://github.com/vi/websocat), open `ws://localhost:8080/connection/websocket` from another terminal and send two commands:

```json
{"id":1,"connect":{}}
{"id":2,"subscribe":{"channel":"news"}}
```

The server answers each with the same `id`. It sends `{}` every 25 seconds, and disconnects a client that does not answer with `{}` within 8 seconds.

## Publish a message

```sh
curl http://localhost:8080/api/publish \
  -H 'X-API-Key: local-secret' \
  -H 'Content-Type: application/json' \
  -d '{"channel":"news","data":{"text":"hello"}}'
```

The answer is `{"result":{}}`, and the client gets:

```json
{"push":{"channel":"news","pub":{"data":{"text":"hello"}}}}
```
