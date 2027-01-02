---
title: Platforms
description: Which devices sous-push reaches, who delivers the messages, what each platform supports, and what was not tested with a real device.
order: 1
---

sous-push does not deliver messages itself. Apple, Google, Huawei, Microsoft, KaiOS, UBports, UnifiedPush distributors and the makers of browsers wake phones, computers and browsers, each through a push service of their own. sous-push gives them each message in the form that they want, repeats it when they are busy, and tells you what they answered.

| Device | Who delivers | You need | Set up |
| --- | --- | --- | --- |
| iPhone, iPad and Mac apps | Apple, APNs | membership in the Apple Developer Program | [Apple](../apns/), then [the app](../../clients/ios-and-macos/) |
| Android phones and tablets with Google Play | Google, Firebase Cloud Messaging | a Firebase project | [Firebase](../fcm/), then [the app](../../clients/android/) |
| Browsers, on computers and phones | the push service of the browser: Google, Mozilla, Apple or Microsoft | a key that you create, and no account | [Web Push](../web-push/), then [the site](../../clients/web/) |
| De-Googled Android (GrapheneOS, CalyxOS, LineageOS, /e/OS) | the user's UnifiedPush distributor (ntfy, Sunup, NextPush, self-hosted) | `[<app>.web_push]` and `[<app>.unified_push]` (optional) | [UnifiedPush](../unifiedpush/), then [Android](../../clients/android/#unifiedpush-de-googled-android) |
| KaiOS feature phones (2.5, 3.0, 4.0) | KaiOS push servers | `[<app>.web_push]` and `[<app>.kaios]` (optional) | [KaiOS](../kaios/), then [KaiOS service worker](../../clients/web/#kaios) |
| Android with HMS Core and HarmonyOS 2–4 | Huawei, HMS Push Kit | an AppGallery Connect app (optional) | [Huawei HMS](../huawei/) |
| HarmonyOS 5+ (HarmonyOS Next) | Huawei, Push Kit v3 | an AppGallery Connect service account (optional) | [HarmonyOS Next](../harmonyos/), then [the app](../../clients/harmonyos/) |
| Ubuntu Touch phones and tablets | UBports (`push.ubports.com`) | your app ID, no credentials (optional) | [Ubuntu Touch](../ubuntu-touch/) |
| Windows desktop apps (Windows App SDK) | Microsoft, WNS | a Microsoft Entra ID app registration (optional) | [Windows (WNS)](../windows/) |
| Linux mobile (postmarketOS / Nura, Mobian, PureOS), Linux desktop, standalone Android | sous-push directly (WebSocket) | `[<app>.direct]` (optional) | [Direct WebSocket](../direct/), then [Linux](../../clients/linux/) or [Android](../../clients/android/#direct-connection-without-google-play-or-unifiedpush) |

A provider can be used alone. An app in sous-push with only `[shop.web_push]` is complete.

## What a message can have

UnifiedPush and KaiOS use the Web Push column below (with RFC 8291 `aes128gcm` for browsers, UnifiedPush, and KaiOS 3/4, and draft-04 `aesgcm` for KaiOS 2.5 when registered with `encoding: "aesgcm"`). Note that distributors such as ntfy ignore `TTL`, `Topic`, and `Urgency` headers, and KaiOS 2.5 ignores `timestamp`.

| In the message | Apple | Android (FCM) | Huawei HMS | HarmonyOS Next | Ubuntu Touch | Windows (WNS) | Browser / UnifiedPush / KaiOS | Direct WebSocket |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `title`, `text` | yes | yes | yes | yes | yes (`card.summary` / `body`) | yes (toast `<text>`) | yes | yes |
| `subtitle` | a line of its own | first line of the text | first line of the text | first line of the text | first line of `card.body` | second `<text>` line | first line of the text | yes (own field) |
| `link` | your app opens it | your app opens it | HTTPS opens URL, else app | your app opens it (`clickAction.data`) | `card.actions` and `data.message` | in `<toast launch>` for your app | opened by a click | yes (for your client) |
| `data` | for your app | for your app | JSON string for your app | `clickAction.data` / `extraData` | `data.message` for your app | `<toast launch>` or raw body | only for your service worker | yes (JSON object) |
| `category` | groups the messages | the notification channel | the notification channel | required Huawei category (default `MARKETING`) | not used | Notification Center `<header>` | not used | yes |
| `urgency` | can break through a Focus | wakes a sleeping phone, unless it is `low` | `LOW` or `NORMAL` importance | follows approved `category` | `low` omits sound and vibrate | `X-WNS-PRIORITY` (`1`/`2`/`3`) and `scenario="urgent"` | wakes a sleeping device, unless it is `low` | yes (`low`, `normal`, `urgent`) |
| `replace_key` | replaces the shown message | replaces the shown message | replaces the shown message (`tag`) | replaces the shown message (`notifyId`) | `replace_tag` and `notification.tag` | omitted (needs raw + app code) | replaces it, but not in Safari | yes (`replace_id`) |
| `expires_in` | yes | yes (up to 28 days) | yes (up to 15 days) | yes (up to 15 days) | yes (`expire_on`, default 1 day) | yes (`X-WNS-TTL`, min 1 s) | yes | yes (`device_offline` wait) |
| `image` | yes | yes | yes (HTTPS) | omitted (needs `images:verify`) | omitted (not supported) | yes (`<image src>`) | yes | yes (URL; client downloads) |
| `actions` | yes (in app data) | yes (in app data) | up to 3 buttons | omitted (not supported) | omitted (not supported) | up to 5 `<action>` buttons | yes | yes (array for client) |
| `sound` | yes | yes | yes | yes (not for `MARKETING`) | yes | yes (`<audio>`) | not supported | yes |
| `badge` | yes | yes | omitted (needs launcher `class`) | yes (`setNum`, up to 99) | yes (`emblem-counter`) | omitted (not in Windows App SDK) | not supported | yes |
| `silent` | background push | data message | data message | background message (`push-type: 6`) | `data.message` only (no card) | raw notification (`wns/raw`) | `not_supported` | yes (`"silent": true`) |
| `live_activities` | yes (iOS, including broadcast channels) | not supported | not supported | not supported | not supported | not supported | not supported | not supported |
| `encryption` | RFC 8291 (`mutable-content: 1`, neutral fallback) | RFC 8291 (data message) | RFC 8291 (data message) | RFC 8291 (`push-type: 6`) | RFC 8291 (neutral card + push-helper) | toast cannot be encrypted (`wns/raw` for `sealed`) | built-in wire encryption (no double-encryption) | RFC 8291 (`sous_push.sealed`) |

[Sending](../../guides/sending/) explains the fields. The page of each provider has its limits and how the fields arrive there.

## What "accepted" means

A push service answers each request at once, and this answer is the last thing that sous-push learns. A delivery with the state `accepted` is one that the push service has taken over. It does not say that the device got the message or that anybody saw it:

- The device can be off. The push service then keeps the message until it expires, and may keep [only the newest one](../apns/#limits) of an app.
- The user can have turned off the notifications of the app, or a Focus can hide them. The push service accepts the message all the same.
- After an app is deleted, the push service can accept messages for some time before it says that the address is gone.

If a message must not be missed, keep it in your app too, where the user finds it at the next start.

## Not tested with a real device

This is the one list of what was never tried outside of tests. The tests of sous-push use simulators of the push services that follow their documentation.

- **No message was sent to a real push service.** This is true for Apple, Google, Huawei, Microsoft, KaiOS, UBports, UnifiedPush distributors and all browsers. Their real limits, and answers that they do not document, can differ.
- **No example ran on a phone or in an app on a Mac**, and no browser got a message through its push service.
- **Mac apps** use the same way as iPhone apps. Apple's documentation describes both together, with few words about the Mac.
- **Edge on Windows** gets its messages through a service of Microsoft whose documentation is for Windows apps. How it treats the size, the expiry and the replacement of web messages is not documented.
- **`expires_in: 0` in Safari.** Apple's documentation leaves open whether its web push service takes a message that must not wait.
- **The size limit of Google.** Google does not say exactly which bytes it counts. sous-push counts all names and values, so a message that it takes should fit.
- **Huawei HMS Push Kit.** Built from Huawei's official documentation and tested only against the local simulator. HTTP status codes for business errors, `Retry-After` behaviour, exact 4,096-byte counting, and regional marketing limits were not verified with a real AppGallery Connect account or Huawei device.
- **HarmonyOS 5+ (HarmonyOS Next) Push Kit v3 and delivery receipts.** Built from Huawei's official documentation and tested only against the local simulator. PS256 JWT acceptance, image verification rules, delivery receipt callback headers, and mainland China regional restrictions were not verified with a real AppGallery Connect account or HarmonyOS device.
- **Ubuntu Touch (UBports) push.** Built from the UBports developer guide and `lomiri-push-service` source code and tested only against the local simulator. The live `data` size limit (2 KB in docs vs 4,096 bytes in server code), live pending-queue cap, and QML / push-helper behaviour were not verified against `push.ubports.com` or an Ubuntu Touch device.
- **Windows Push Notification Services (WNS).** Built from Microsoft's Windows App SDK and Entra ID documentation and tested only against the local simulator. The exact Entra scope suffix (Microsoft's pages disagree between `/.default` and `/.default/`), `410` error descriptions distinguishing channel expiry from domain blocks, offline toast caching, and real Windows App SDK desktop delivery were not verified with a real Azure account or Windows machine.
- **Direct WebSocket transport on Linux phones and standalone Android.** Server delivery, offline queuing, ack timeouts, connection replacement, shutdown handback, and two-node PostgreSQL routing are covered by automated tests, but wake-from-sleep behaviour, Phosh/Plasma Mobile/GNOME Mobile D-Bus hint support, the systemd user service, and Android Doze / `specialUse` foreground-service behaviour were not verified on a real phone.
- **UnifiedPush.** Standard RFC 8291 Web Push delivery, HTTP/1.1 distributors, `200`/`201`/`204` acceptance, `507` retries, SSRF blocking, `known_servers`, and optional endpoint confirmation are covered by automated tests against the local simulator, but live delivery through ntfy, Sunup, NextPush, Conversations, or gCompat-UP on a real de-Googled Android phone was not verified.
- **KaiOS (2.5, 3.0, 4.0).** Draft-04 `aesgcm` encryption matches the official draft test vectors byte-for-byte and both `aesgcm` and `aes128gcm` are tested against the local simulator, but KaiOS push servers (`push.kaiostech.com:8443`, JioPhone) were unreachable from our test environment and neither VAPID header acceptance nor delivery to a real KaiOS handset was verified.

This is how far each example was checked:

| Example | Status | Check |
| --- | --- | --- |
| Swift for iOS and macOS (`Push`, `ShopApp`, `LiveActivities`, `Tracking`, `Reading`, `PushEncryption`, `NotificationService`, `EncryptedNotificationService`) | Compiled | Type-checked with `swiftc -typecheck -swift-version 6` against the iOS 17 and macOS 14 SDKs. `Push.swift` also ran on a Mac and registered a made-up device token with a real sous-push. |
| Kotlin for Android (`Push`, `PushService`, `MainActivity`, `Tracking`, `Reading`, `PushEncryption`, `AndroidManifest.xml`) | Compiled | Compiled with `kotlinc -Wextra` against Android SDK 37.0 (with Firebase Messaging stubs, and earlier with Firebase Messaging 25.1.2 and 26.0.3); manifest validated with `xmllint`. |
| Swift and Kotlin for React Native (`NativePushBridge.swift`, `NativePushModule.kt`) | Compiled | Type-checked with `swiftc -typecheck -swift-version 6` (iOS 17 SDK) and compiled with `kotlinc -Wextra` (Android SDK 37.0 with React Native spec stubs). |
| TypeScript for React Native (`NativePush.ts`, `push.ts`) | Type-checked (earlier) | Earlier registration-only version checked with React Native 0.89 types; updated module with `reportRead` and `joinActivityChannel` was not re-run against React Native codegen. |
| Swift and Kotlin for Flutter (`AppDelegate.swift`, `MainActivity.kt`) | Not re-compiled | Earlier registration-only version compiled against Flutter's stable interfaces; updated version adding `Tracking`, `Reading` and `LiveActivities` was not re-compiled against Flutter SDK headers/jars. |
| Dart for Flutter (`push.dart`) | Not compiled | `dart` / Flutter SDK was not installed in the check environment. |
| Kotlin for Android (UnifiedPush) | Not compiled | Checked against `org.unifiedpush.android:connector:3.3.6` source signatures; not compiled with Gradle or tested on a real Android device. |
| Kotlin for Android (direct WebSocket) | Not compiled | Uses OkHttp WebSocket APIs; not compiled with Gradle or tested on a real Android device. |
| JavaScript for websites (`push.js`, `page.js`, `push-worker.js`, tracking, clearing) | Syntax-checked & ran in Chromium | All blocks checked with `node --check`; registration and push display ran in Chromium against a real sous-push with a made-up subscription. Not tried in Firefox or Safari. |
| JavaScript for KaiOS (`kaios-worker.js`) | Syntax-checked | Checked with `node --check`; not run on a KaiOS device or simulator. |
| Python + `libnotify` / `systemd` for Linux mobile and desktop | Syntax-checked | Checked with `python3 -m py_compile`; not run on a Linux phone or desktop notification daemon. |
| ArkTS for HarmonyOS Next (`EntryAbility.ets`) | Not compiled | DevEco Studio / HarmonyOS SDK was not installed; not tested on a real HarmonyOS device. |
| QML for Ubuntu Touch | Not compiled | Clickable / Ubuntu Touch SDK was not installed; not run on an Ubuntu Touch device. |
