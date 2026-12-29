---
name: sous-realtime
description: >
  Use when an app sends messages to its clients in real time through sous-realtime, a self-hosted
  server with channels, history, recovery of missed messages, presence, activity such as typing, and
  online status: publishing from a backend, connecting clients over WebSocket, HTTP streaming or
  SSE, namespaces and permissions, webhooks, hosting it, moving from Centrifugo, or choosing
  between the task skills listed in this file. Read first, before any other sous-realtime skill.
metadata:
  purpose: >-
    Entry point for sous-realtime. States the rules every task shares (who decides what, what is
    guaranteed, which values are secret, what not to take over from Centrifugo) and routes to the
    clients, activity and hosting skills.
  type: core
  library: 'sous-realtime'
  library_version: '1.0.0'
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/start/introduction.md'
  - 'cookieMonsterDev/kitchen:apps/sous-realtime/GLOSSARY.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/clients.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/channels.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/api.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/webhooks.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/compatibility.md'
---

# sous-realtime

sous-realtime is one server that keeps connections to the clients of an app and delivers messages
to them. One node keeps everything in memory. Several share it through Redis or Valkey.

1. A client connects over [WebSocket, HTTP streaming or SSE](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/clients/)
   and subscribes to channels, such as `chat:room-1`.
2. The backend stores what has happened in its own database, then publishes a message to the channel
   with an HTTP request.
3. sous-realtime sends it to every subscriber.

Clients use any standard WebSocket library (or HTTP streaming / SSE) speaking newline-delimited
JSON, and the backend calls the server API with plain HTTP. Settings, defaults and features are
**not** those of Centrifugo.

## Task skills

| Need to…                                                                       | Read                     |
| ------------------------------------------------------------------------------ | ------------------------ |
| Connect clients, sign tokens, choose who may do what, publish, recover messages | `sous-realtime-clients`  |
| Show typing, cursors or other activity, and who is online or away              | `sous-realtime-activity` |
| Run the Docker image, a proxy, several nodes with Redis, webhooks, telemetry, or move from Centrifugo | `sous-realtime-hosting`  |

## Rules for every task

- **The backend owns the data.** Store a message first and publish it afterwards. sous-realtime is
  not a database: a history is short, and gone when the node or Redis restarts.
- **Live messages arrive at most once.** In a namespace with a history, a client that comes back
  gets what it missed, or learns that it could not. In every other one, load the current state in the
  event `subscribed`.
- **Everything is closed until a namespace opens it.** The part of a channel name before the first
  colon is its namespace, `default` without one. A channel in a namespace that is not configured does
  not exist.
- **The API key stays on the backend.** Whoever has it can publish and read everywhere, unless the
  key is limited to methods and namespaces.
- **A client never gets the secret of tokens.** It gets a token that the backend has signed for it.
- **A user is any person, device or service with an ID.** A connection without one is anonymous, which
  is normal when nothing identifies the clients. `SOUS_REALTIME_ALLOW_ANONYMOUS=true` lets everybody
  connect like that, and a token without `sub` only those who have one.
- **Errors come with the status `200`.** Look for `error` in the answer of the server API, not only
  at the status.
- **Decide by codes, not by texts.** Ignore fields and event types you do not know.

## Common Mistakes

- **CRITICAL — Copying a Centrifugo configuration.** Its options do not exist here: there is no
  `config.json`, and `allow_subscribe_for_client` is `subscribe = "users"`. See
  [the old and the new names](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/moving-from-centrifugo/#write-the-configuration).
- **CRITICAL — Calling the server API from a browser.** That publishes the API key.
- **HIGH — `subscribe = "everyone"` for channels that are not public.** Anybody can then read them.
  Leave the option out and use a token for the channel, or set `"backend"`.
- **HIGH — Using a message as the only copy of something.** A client that is offline does not get it.
- **MEDIUM — One channel for everything.** Each client then gets, and can read, what is for others.
  Use one channel for each thing that is shown, such as `order:17`.
- **MEDIUM — Using the names that begin with `activity:` or `status`.** They belong to the server
  while the feature is on.

## References

- [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/getting-started/): how to try it locally.
- [Glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/GLOSSARY.md): what channel, namespace, position, epoch, actor and feed mean.
- [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/api/): every method, field and code.
- [Clients](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/clients/): wire protocol, WebSocket library examples and SSE.
- [Compatibility](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/compatibility/): transports, and what differs from Centrifugo or is missing.
