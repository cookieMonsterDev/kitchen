---
title: Platforms
description: Which devices sous-push reaches, who delivers the messages, what each platform supports, and what was not tested with a real device.
order: 1
---

sous-push does not deliver messages itself. Only Apple, Google and the makers of browsers can wake a phone or a browser, each through a push service of their own. sous-push gives them each message in the form that they want, repeats it when they are busy, and tells you what they answered.

| Device | Who delivers | You need | Set up |
| --- | --- | --- | --- |
| iPhone, iPad and Mac apps | Apple, APNs | membership in the Apple Developer Program | [Apple](../apns/), then [the app](../../clients/ios-and-macos/) |
| Android phones and tablets with Google Play | Google, Firebase Cloud Messaging | a Firebase project | [Firebase](../fcm/), then [the app](../../clients/android/) |
| Browsers, on computers and phones | the push service of the browser: Google, Mozilla, Apple or Microsoft | a key that you create, and no account | [Web Push](../web-push/), then [the site](../../clients/web/) |

Everything else gets nothing from sous-push, such as an app on an Android phone without Google Play.

A provider can be used alone. An app in sous-push with only `[shop.web_push]` is complete.

## What a message can have

| In the message | Apple | Android | Browser |
| --- | --- | --- | --- |
| `title`, `text` | yes | yes | yes |
| `subtitle` | a line of its own | first line of the text | first line of the text |
| `link` | your app opens it | your app opens it | opened by a click |
| `data` | for your app | for your app | only for your service worker |
| `category` | groups the messages | the notification channel | not used |
| `urgency` | can break through a Focus | wakes a sleeping phone, unless it is `low` | wakes a sleeping device, unless it is `low` |
| `replace_key` | replaces the shown message | replaces the shown message | replaces it, but not in Safari |
| `expires_in` | yes | yes | yes |

[Sending](../../guides/sending/) explains the fields. The page of each provider has its limits and how the fields arrive there.

sous-push sends only messages that people see. It cannot send images, buttons, sounds of your own, numbers on the app icon, silent updates or Live Activities.

## What "accepted" means

A push service answers each request at once, and this answer is the last thing that sous-push learns. A delivery with the state `accepted` is one that the push service has taken over. It does not say that the device got the message or that anybody saw it:

- The device can be off. The push service then keeps the message until it expires, and may keep [only the newest one](../apns/#limits) of an app.
- The user can have turned off the notifications of the app, or a Focus can hide them. The push service accepts the message all the same.
- After an app is deleted, the push service can accept messages for some time before it says that the address is gone.

If a message must not be missed, keep it in your app too, where the user finds it at the next start.

## Not tested with a real device

This is the one list of what was never tried outside of tests. The tests of sous-push use simulators of the push services that follow their documentation.

- **No message was sent to a real push service.** This is true for Apple, Google and all browsers. Their real limits, and answers that they do not document, can differ.
- **No example ran on a phone or in an app on a Mac**, and no browser got a message through its push service.
- **Mac apps** use the same way as iPhone apps. Apple's documentation describes both together, with few words about the Mac.
- **Edge on Windows** gets its messages through a service of Microsoft whose documentation is for Windows apps. How it treats the size, the expiry and the replacement of web messages is not documented.
- **`expires_in: 0` in Safari.** Apple's documentation leaves open whether its web push service takes a message that must not wait.
- **The size limit of Google.** Google does not say exactly which bytes it counts. sous-push counts all names and values, so a message that it takes should fit.

This is how far each example was checked:

| Example | Check |
| --- | --- |
| Swift for iOS and macOS | compiled for iOS 17 and macOS 14 with Xcode 27. `Push.swift` also ran on a Mac and registered a made-up device token with a real sous-push. |
| Kotlin for Android | compiled for Android 17 with Firebase Messaging 25.1.2 and 26.0.3 |
| JavaScript for websites | ran in Chromium against a real sous-push, with a made-up subscription and a push from the developer tools. Not tried in Firefox and Safari. |
| Swift and Kotlin for Flutter | compiled with the interfaces of Flutter's stable version |
| Dart for Flutter | not compiled |
| TypeScript for React Native | checked with the types of React Native 0.89. The native module behind it is described, not written. |
