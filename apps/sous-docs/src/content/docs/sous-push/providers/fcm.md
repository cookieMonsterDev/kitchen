---
title: Firebase
description: Create a service account for Firebase Cloud Messaging, configure it in sous-push, and solve problems with it.
order: 3
---

Messages to Android apps go through Firebase Cloud Messaging, FCM. Google still delivers every message on those devices, and `accepted` means Google accepted the request—not that the device received or showed the notification. It costs nothing and needs a Firebase project, the same one that the app is built with. sous-push signs in to it with a service account.

## Create a service account

1. Open the [Firebase console](https://console.firebase.google.com) and create a project, or open the one of your app. Add your Android app to it if it is not there.
2. In **Settings**, **General**, open the tab **Cloud Messaging** and check that the **Firebase Cloud Messaging API** is enabled.
3. Open the project in the [Google Cloud console](https://console.cloud.google.com/iam-admin/serviceaccounts) and create a service account for sous-push. Give it one role: **Firebase Cloud Messaging API Admin**.
4. Open the service account, then **Keys**, **Add key**, **Create new key**, and choose **JSON** ([Google's instructions](https://docs.cloud.google.com/iam/docs/keys-create-delete)). The file is downloaded once.

The Firebase console can also make a key in **Settings**, **Service accounts**. This is quicker, but that account may do far more in your project than send messages, so [Google advises against it](https://firebase.google.com/docs/cloud-messaging/control-access). The key stays valid until you delete it, also when the person who made it leaves.

If **Create new key** is refused, your organization forbids such keys. Google does this by default for organizations since May 2024, and an administrator can allow it for this project. sous-push cannot sign in to Google in another way.

## Configure sous-push

```toml
[shop.fcm]
service_account_file = "/run/secrets/firebase.json"
```

The file also names the project, so nothing else is needed. `service_account` takes its whole text instead. [Configuration](../../reference/configuration/) has the other settings. The server must reach `fcm.googleapis.com` and `oauth2.googleapis.com` on port 443.

## Installation IDs and tokens

FCM knows an app on a phone by its Firebase installation ID. Older apps use registration tokens, which are [deprecated](https://firebase.google.com/docs/cloud-messaging/migrate/tokens-to-fids). A registration takes both, as `"fcm": { "fid": "..." }` or `"fcm": { "token": "..." }`. Google takes no token as `fid`, so the app must say which one it has.

When an app changes from tokens to installation IDs, Google refuses its old token. If the app keeps its device ID, the new address replaces the old one. If it does not, name the old token in `replaces`.

## Import devices

If another server sends to your Firebase project now, sous-push can take over its devices and topics. [Moving from Firebase](../../guides/moving-from-firebase/) shows how.

## iPhones through Firebase

An iPhone app that already uses Firebase can register its FCM address too, with the platform `ios`. FCM then passes the message on to Apple, and needs your [Apple key](../apns/) in the Firebase console. Without Firebase in the app, register the device token of Apple instead: it is one service less on the way.

## What Google gets

sous-push sends a notification with data. Android shows it without your code while the app is in the background, and [gives it to the app](../../clients/android/) while it is open.

| In the message | At Google |
| --- | --- |
| `title` | `title` of the notification |
| `subtitle`, `text` | `body`, in two lines |
| `link` | in `sous_push`, a text with JSON in the data |
| `data` | names of their own in the data |
| `category` | `channel_id`: the [notification channel](https://developer.android.com/develop/ui/compose/notifications/channels), which the app must create |
| `urgency` | priority `NORMAL` for `low`, else `HIGH` |
| `replace_key` | `tag`: a new message replaces the one on the screen |
| `expires_in` | `ttl` |

The channel decides about sound and vibration, not the message. A message with the priority `NORMAL` can wait until the phone wakes up. [The preview](../../guides/stories-and-preview/) shows the whole request for your message.

## Limits

- **Size.** The texts, the data and their names can have 4096 bytes together, with the fields that sous-push adds. The payload that Google makes of them for an Apple device has the same limit. sous-push refuses a larger message with `payload_too_large`, before anything is sent.
- **The whole project.** Google takes [600,000 messages a minute](https://firebase.google.com/docs/cloud-messaging/throttling-and-quotas), and sous-push keeps this limit by itself. If other servers use the same project, or Google gave you another quota, set `messages_per_minute`. Several nodes of sous-push share the number.
- **One device.** It can get 240 messages a minute and 5,000 an hour.
- **A device that is off.** Google can [replace a waiting message](https://firebase.google.com/docs/cloud-messaging/customize-messages/collapsible-message-types) by a newer one of the same app. It throws away messages for a phone that was not online for a month, although it accepts them.

## Problems

These are the [reasons](../../reference/reasons/) that you can meet with Google.

| Reason | What to do |
| --- | --- |
| `credentials_refused` | Check the role of the service account, that its key is not deleted, that the API is enabled, and that the file is from the project of the app. If the log says `invalid_grant`, check the clock of the server too. If only messages to iPhones fail, the Apple key in the Firebase console is missing or wrong. |
| `address_of_other_app` | The app is built with another Firebase project than the service account. Compare `project_id` in both files, `google-services.json` in the app and the one of sous-push. |
| `address_invalid` | Google says that the address is not valid. Check that the app does not register a token as `fid`, and that it sends the address unchanged. |
| `device_gone` | The app was deleted, signed off from FCM, or not used for 270 days. sous-push has removed the device. It comes back when the app starts again. |
| `device_throttled` | This device gets too many messages. Send fewer. |
| `speed_limit` | sous-push itself waits, to stay below `messages_per_minute`. Raise it only if Google gave you a higher quota. |
| `provider_throttled` | Google asks the whole project to slow down. sous-push waits and tries again. If this happens often, another server uses the same project, or you need a higher quota. |
| `provider_unavailable` | Google has a problem. sous-push tries again, after longer and longer times. |
| `provider_unreachable` | Check DNS and the firewall of the server for the two addresses above. |

When Google refuses the service account itself, sous-push pauses all messages to Google, tries one of them from time to time, and sends the [event](../../guides/webhooks/) `provider.alert`. Correct the problem, and restart sous-push if the file is another one. The messages that have not expired then go out.

Two cases are different:

- **Google refuses only an access token,** which sous-push gets with the service account. You get the event, but have nothing to do: sous-push gets a new token by itself. Until then, the messages of the app can wait for about a minute.
- **The Apple key in the Firebase console is wrong.** Messages to iPhones fail at once and are not sent again. You get the event, and messages to Android go on.
