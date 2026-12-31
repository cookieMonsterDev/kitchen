---
title: Reading and clearing
description: Report what a user has read, so that messages that wait are not sent, and notifications disappear from the user's other devices.
order: 20
---

Somebody who reads a message on the computer does not need its notification on the phone any more. When your app or your backend reports that a user has read something, sous-push does two things:

- **It stops what still waits.** A device that has not got the message gets nothing. Its delivery ends as `skipped` with the reason [`already_read`](../../reference/reasons/). This always works, without any setting.
- **It clears what is shown.** The notification disappears from the user's other devices. This is an **optional feature** and is off by default for every app.

## Turn on clearing

```toml
# SOUS_PUSH_APPS
[shop.clear_everywhere]
silent_updates = true
```

- **Without `silent_updates`,** the next notifications to the user clear the ones that were read. This costs no additional push, but until then the old ones stay.
- **With `silent_updates`,** sous-push also sends a [silent update](../rich-notifications/#silent-background-updates) to the user's other phones and computers right away.

Your app removes the notifications, because neither Apple nor Google nor a browser does it on behalf of a server. Add a few lines on [iOS and macOS](../../clients/ios-and-macos/#clear-what-was-read), on [Android](../../clients/android/#clear-what-was-read) and to the [service worker](../../clients/web/#clear-what-was-read) of a website.

## Report what was read

The app reports it for its own user, with a [client token](../../reference/api/#client-tokens) whose `can` has `"read"`:

```sh
curl https://push.example.com/v1/client/read \
  --header "Authorization: Bearer $CLIENT_TOKEN" \
  --json '{ "messages": ["msg_01a2c2ef811e76248f25069f99592593"] }'
```

If the token also has the claim `device`, that device gets no silent update, because the app there knows already. Your backend can report the same for any user:

```sh
curl https://push.example.com/v1/apps/shop/users/ann/read \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{ "replace_key": "chat-12" }'
```

Both answer how many deliveries were stopped, and how many notifications the user's devices will clear:

```json
{ "stopped": 1, "cleared": 1 }
```

Without `clear_everywhere`, `cleared` is always 0. A report has exactly one of these fields:

| Field | What the user has read |
| --- | --- |
| `messages` | 1 to 100 messages by their IDs. The app finds the ID of a message in `sous_push.id` |
| `replace_key` | All messages with this [`replace_key`](../sending/#replace-an-older-message) |
| `group` | All messages of this [group](../limits-and-grouping/). The next message of the group is then sent at once. This needs `grouping`, and answers `409 feature_off` without it |

- **A key or a group is the easiest for a chat:** when the user opens the chat, report its key, and you need no IDs.
- **The next message with the same key is news.** It is shown again, and is not cleared by the old report.
- **Messages that are [planned](../scheduling/) for later still come** when you report a key or a group. To stop one of them, report its ID or [cancel it](../../reference/api/#cancel-a-message).
- **A report about an old message leaves a newer one alone.** If you report the ID of a message that a newer one with the same key has replaced, the newer one stays on the screen.
- **Repeat a report as often as you like.** It changes nothing, and sends no other silent update.

A report that comes before the time of a [fallback](../fallback/) also means that no fallback event is sent.

## What you can expect

Clearing is best effort. No provider promises it, and nobody can tell you whether a notification has disappeared.

- **iOS and macOS:** Apple treats silent updates as unimportant, asks for no more than two or three an hour, and does not wake an app that the user has closed by force. When Apple refuses one because there were too many, notifications to the device still go out. The next one clears what is left, if the app has a [notification service extension](../../clients/ios-and-macos/#clear-what-was-read).
- **Android:** While the app is in the background, Android shows notifications without running code of the app. So the next notification clears nothing then, and `silent_updates` does the work. A phone that sleeps can get the update later.
- **Browsers** take no silent updates, because each push must show something. The next notification clears the old ones.

Also good to know:

- **A notification carries the last 20 things that the user has read** in the last 24 hours. If the message is so large that not all fit, it has the newest ones. The content of your message always comes first.
- **A message that is on its way** when the user reads it cannot be stopped. sous-push looks again for up to two minutes, and sends the silent update when the message has arrived. If the node stops in this time, only the next notification clears it.
- **A silent update is a message like any other.** It has an ID, a story and events, and is in the [list of messages](../../reference/api/#list-messages). It lives for an hour, and a newer one replaces it.
- **Campaigns keep no record of each user.** Report the ID or the `replace_key` of a campaign's notification in the same way. It is cleared with the next notification, not with a silent update.

What a user has read is deleted after about a day, and when you [erase the user](../../reference/api/#erase-a-user). The time of reading stays with the delivery as `read_at`, for as long as the [records of the message](../../reference/configuration/#retention).
