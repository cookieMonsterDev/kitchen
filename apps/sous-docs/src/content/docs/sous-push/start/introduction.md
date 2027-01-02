---
title: Introduction
description: What sous-push does, how a message goes through it, what it cannot do, and what it needs to run.
order: 1
---

sous-push is a self-hosted server that sends push notifications to iPhones, iPads, Macs, Android devices (with Google Play or UnifiedPush), HarmonyOS Next, KaiOS, Ubuntu Touch, Linux mobile, Windows and browsers. Your backend makes one request for a message or campaign. sous-push finds the devices of its users, enforces rules like preferences, quiet hours and frequency limits, sends through each device's provider, and tries again when one of them has a problem.

When a notification does not arrive, it is usually hard to find out why. In sous-push, every message can explain itself: what happened to it and when, with a reason for each delay and for each device that did not get it.

## How it works

1. Your app gets an address from Apple, Firebase or the browser, and [registers the device](../../guides/devices/) for its user. It does this through your backend, or directly with a short-lived token that your backend signs.
2. Your backend [sends a message](../../guides/sending/) to users, by the IDs that your product already has. sous-push stores the message and answers with its ID.
3. sous-push hands the message to the provider of each device. If a provider cannot take it now, sous-push tries again until the message expires. If a provider says that an address no longer exists, sous-push removes the device.
4. The provider brings the message to the device, and your app or the system shows it.
5. sous-push tells your backend with [webhooks](../../guides/webhooks/) what failed, what waits for long and which devices were removed.

## Every message can explain itself

- A [preview](../../guides/stories-and-preview/#preview-a-message) says what would happen if you sent a message now: which devices would get it, which would not and why, and the exact payload for each provider. Nothing is sent.
- The [story](../../guides/stories-and-preview/#read-the-story) of a message says what happened to it on each device: when it was sent, how long it waited and for what, and how it ended.
- ["Why not"](../../guides/stories-and-preview/#ask-why-a-user-got-nothing) answers the question of your support team: why did this user not get this message?

All three use the same reasons. Each has a code for your program, a sentence for people and, where something can be done, a remedy:

```json
{
  "code": "all_devices_removed",
  "sentence": "All devices of the user were removed.",
  "remedy": "The app must register again. See the reason of each device."
}
```

[Reasons](../../reference/reasons/) lists all of them.

## What it cannot do

- **Apple, Google, Huawei, Microsoft, KaiOS, UBports, UnifiedPush distributors and the push services of browsers still deliver the messages on their respective platforms.** sous-push talks to them for you and does not replace them. You still need the provider account for platforms that require one (such as Apple, Firebase, Huawei or Microsoft). Browsers need no account, and optional [direct WebSocket transport](../../providers/direct/) delivers straight from sous-push without a third-party relay.
- **"Accepted" does not mean "shown".** Accepted by a provider means that the provider took the message—not that the device received or showed it. A provider does not tell sous-push whether the device was reached, whether the user has turned notifications off, or whether anybody looked (unless you turn on [tracking](../../guides/tracking/) or use direct WebSocket delivery).
- **A message can arrive twice.** This can happen after a crash or when a provider does not answer. It is rare, limited, and often invisible, but nobody can rule it out. [Sending](../../guides/sending/#when-a-message-can-arrive-twice) has the details.
- **No web interface, A/B tests, email/SMS, in-app messages or mobile SDKs.** sous-push is an HTTP API and small copy-paste client examples. For email or SMS when a push is not opened, use [fallback webhooks](../../guides/fallback/).

## What it needs

- Credentials of at least one provider: a key of [Apple](../../providers/apns/), a service account of [Firebase](../../providers/fcm/), or a key for [Web Push](../../providers/web-push/), which you create yourself. [Platforms](../../providers/platforms/) shows which devices need which.
- One machine with a local disk. The database is a SQLite file, so no database server is needed. It is for one node. For several, use [PostgreSQL](../../guides/hosting/#run-several-nodes).
- An app or a site that asks for permission and registers its devices: [iOS and macOS](../../clients/ios-and-macos/), [Android](../../clients/android/), [Web](../../clients/web/), [React Native and Flutter](../../clients/react-native-and-flutter/).

## Where to go next

- [Getting started](../getting-started/) sends a first message on your computer, without an account at any provider.
- [Stories and preview](../../guides/stories-and-preview/) shows how to find out what happened to a message.
- [Hosting](../../guides/hosting/) runs it on a server.
- [Performance](../../reference/performance/) has the rates, the times and the memory of one node, and a comparison with Gorush.
- The [glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/GLOSSARY.md) defines the terms used here.
