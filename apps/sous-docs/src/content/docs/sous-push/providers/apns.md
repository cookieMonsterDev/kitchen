---
title: Apple
description: Create a key for the Apple Push Notification service, configure it in sous-push, and solve problems with it.
order: 2
---

Messages to iPhone, iPad and Mac apps go through the Apple Push Notification service, APNs. Apple still delivers every message on those devices, and `accepted` means Apple accepted the request—not that the device received or showed the notification. It needs a key from your developer account, which does not expire. For this, you must be a member of the Apple Developer Program.

## Create a key

You need the role Account Holder or Admin ([Apple's instructions](https://developer.apple.com/help/account/keys/create-a-private-key/)).

1. Open [Certificates, Identifiers & Profiles](https://developer.apple.com/account/resources), click **Identifiers**, and open the App ID of your app. Turn on **Push Notifications** and save.
2. Click **Keys** in the sidebar, then the add button (+).
3. Give the key a name, tick **Apple Push Notification service**, and click **Configure** next to it.
4. Choose the environment and the type. **Team Scoped** works for all your apps. A **Topic Specific** key works only for the bundle IDs that you choose. Then click **Continue** and **Confirm**.
5. Click **Download**. You get a file with the ending `.p8`. **Apple gives it to you only once**, so keep it in a safe place.
6. Copy the key ID, which appears below the name of the key, and the team ID from the membership details of your account.

## Configure sous-push

```toml
[shop.apns]
team_id = "TEAM123456"
topic = "com.example.shop"
key_id = "KEY1234567"
key_file = "/run/secrets/apns.p8"
```

- **`topic`** is the bundle ID of the app, as in Xcode. If the Mac app has another one, add `macos_topic`.
- **`key_file`** is the downloaded file. `key` takes its whole text instead.

[Configuration](../../reference/configuration/) has the other settings and their default values. The server must reach `api.push.apple.com`, and `api.sandbox.push.apple.com` for the sandbox, on port 443. A proxy or firewall in between must let HTTP/2 through.

## Sandbox and production

Apple has two separate environments. An app that Xcode puts on a phone during development gets a device token for the **sandbox**. An app from TestFlight or the App Store gets one for **production**. A token of one is unknown in the other, so each registration names its `environment`, and sous-push sends to the right one.

New keys work in only one of the two, and older ones in both ([Apple](https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns)). With a key for each, add the one for the sandbox:

```toml
[shop.apns]
team_id = "TEAM123456"
topic = "com.example.shop"
key_id = "KEY1234567"
key_file = "/run/secrets/apns.p8"
sandbox_key_id = "KEY7654321"
sandbox_key_file = "/run/secrets/apns-sandbox.p8"
```

Without `sandbox_key_id`, sous-push uses `key_id` for both. This is right for an older key, and as long as you send to only one of the two.

## What Apple gets

| In the message | At Apple |
| --- | --- |
| `title`, `subtitle`, `text` | `title`, `subtitle` and `body` of the alert, with the default sound |
| `link` | `sous_push.link`, which [your app opens](../../clients/ios-and-macos/) |
| `data` | names of their own beside `aps` |
| `category` | `thread-id`: the system groups the messages of one category |
| `urgency` | `low` arrives without light and sound, `normal` is an ordinary message, `urgent` is a [time-sensitive](https://developer.apple.com/documentation/usernotifications/unnotificationinterruptionlevel/timesensitive) one |
| `replace_key` | `apns-collapse-id`: a new message replaces the one on the screen |
| `expires_in` | `apns-expiration` |

An `urgent` message breaks through a Focus only if the app has the capability Time Sensitive Notifications, and the user can still turn this off. [The preview](../../guides/stories-and-preview/) shows the whole request for your message.

## Limits

- **Size.** The content can have 4096 bytes. sous-push refuses a larger message with `payload_too_large`, before anything is sent.
- **A device that is off.** Apple keeps [only one message for each app](https://developer.apple.com/documentation/usernotifications/sending-notification-requests-to-apns) on a device, most often the newest, until it expires.
- **One device.** Apple slows down many messages to the same device, but does not say how many are too many.
- **`low` messages** can arrive late and together, to save the battery.

## Problems

These are the [reasons](../../reference/reasons/) that you can meet with Apple.

| Reason | What to do |
| --- | --- |
| `address_invalid` | The usual cause is that the app registers with the wrong `environment`. Look at [how the app chooses it](../../clients/ios-and-macos/#talk-to-sous-push). |
| `address_of_other_app` | The token belongs to another bundle ID than `topic`. Check it in Xcode, and `macos_topic` for a Mac app. |
| `topic_refused` | The key may not send to this bundle ID. Check `topic`, and the bundle IDs of a Topic Specific key. |
| `credentials_refused` | Check that `key_id` belongs to the key file, that `team_id` is right, that the key is not revoked, and that it works in this environment. Also check the clock of the server: Apple refuses a signature that is more than an hour old. |
| `device_gone` | The app was deleted, or the token has ended. sous-push has removed the device. It comes back when the app starts again. |
| `device_throttled` | This device gets too many messages. Send fewer, or use a `replace_key` for messages that make older ones useless. |
| `provider_unavailable` | Apple has a problem. sous-push waits 15 minutes before it tries again, [as Apple asks](https://developer.apple.com/documentation/usernotifications/handling-notification-responses-from-apns). `retry_after` changes this. A message that would expire before then fails at once. |
| `provider_unreachable` | Check DNS and the firewall of the server for the two addresses above. |

After `credentials_refused` and `topic_refused`, sous-push pauses all messages to this environment, tries one of them from time to time, and sends the [event](../../guides/webhooks/) `provider.alert`. Correct the configuration and restart sous-push. The messages that have not expired then go out.
