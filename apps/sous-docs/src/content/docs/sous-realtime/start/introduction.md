---
title: Introduction
description: What sous-realtime does, how a message reaches the users of an app, and what works so far.
order: 1
---

sous-realtime is a self-hosted server that keeps connections to the users of your app and delivers messages to them in real time. It does the job of [Centrifugo](https://centrifugal.dev) and speaks its client protocol, for which there are official client SDKs.

> **Status:** in development. So far one node accepts WebSocket connections without tokens, and delivers what clients or your backend publish. Tests with the official SDKs follow.

## How it works

1. A browser or app connects with one of the [client SDKs](https://centrifugal.dev/docs/transports/client_sdk) and subscribes to channels, such as `news`.
2. Your backend, or another client, publishes a message to a channel.
3. sous-realtime sends it to every connection that is subscribed to the channel.

## Where to go next

- [Getting started](../getting-started/) runs a server and sends a first message.
- [Configuration](../../reference/configuration/) has every setting.
- [Performance](../../reference/performance/) compares it with Centrifugo.
- [Design decisions](../../internals/design-decisions/) has the reasons behind it.
- The [glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/GLOSSARY.md) defines the terms used here.
