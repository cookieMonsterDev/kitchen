---
title: Introduction
description: What sous-realtime does, and how a message reaches the clients of an app.
order: 1
---

sous-realtime is a self-hosted server that keeps connections to the clients of your app, such as browsers, phones or machines, and delivers messages to them in real time.

- **Channels** with permissions, history, recovery of missed messages, and presence
- **Activity:** what somebody is doing in a channel right now, such as typing. Your app names the kinds
- **Status:** who is online, away, or whatever your app calls it, and when they were active last
- **Clients** through WebSocket, HTTP streaming or SSE, with JSON or Protobuf
- **Authentication** with tokens, or by asking your backend
- **A server API** to publish, and to control connections
- **Webhooks** when channels get subscribers, and when users come or go
- **One node or several**, which share everything through Redis or Valkey

## How it works

1. A client connects over [WebSocket, HTTP streaming or SSE](../../guides/clients/) and subscribes to channels, such as `news`.
2. Your backend, or another client, publishes a message to a channel.
3. sous-realtime sends it to every connection that is subscribed to the channel.

## Where to go next

- [Getting started](../getting-started/) runs a server and sends a first message.
- [Clients](../../guides/clients/) shows the wire protocol and examples with WebSocket libraries and SSE.
- [Authentication](../../guides/authentication/) and [Channels](../../guides/channels/) explain what most apps need.
- [Activity](../../guides/activity/) and [Status](../../guides/status/) show what others are doing and who is there, and [Webhooks](../../guides/webhooks/) tell your backend.
- [Hosting](../../guides/hosting/) is about Docker, proxies and several nodes, and [Moving from Centrifugo](../../guides/moving-from-centrifugo/) about a switch.
- [Agent skills](../agent-skills/) teach a coding agent all of this.
- [Configuration](../../reference/configuration/) has every setting.
- [Compatibility](../../reference/compatibility/) lists the transports and what differs from Centrifugo or is missing.
- [Performance](../../reference/performance/) has the throughput, the latency, and the memory per connection.
- [Design decisions](../../internals/design-decisions/) has the reasons behind it.
- The [glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/GLOSSARY.md) defines the terms used here.
