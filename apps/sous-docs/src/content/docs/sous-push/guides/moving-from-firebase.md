---
title: Moving from Firebase
description: Import the devices and topics of a Firebase project, and move iPhones from Firebase to Apple without losing or doubling a message.
order: 10
---

An app that uses Firebase Cloud Messaging now can move without a break. You import the addresses that you have, and sous-push sends to them through the same Firebase project. When the users get a new version of the app, it registers itself, and iPhones can then get their messages from Apple directly.

## Before you begin

- **Configure [Firebase](../../providers/fcm/) for the app** with the project that the app is built with. An address works only with its own project.
- **Make a list of your addresses.** Firebase has no list of them that you could download. They are in the database of the backend that sends to them now, with the user of each.
- **Every device needs a user.** If your app has no accounts, take an ID that the app can also send later, such as its own ID of the installation.

## Write the file

Each row is a device, as JSON Lines:

```json
{"user": "ann", "token": "<FCM token>", "platform": "android", "topics": ["news"], "attributes": {"plan": "pro"}}
{"user": "bob", "fid": "<Firebase installation ID>", "platform": "ios", "language": "de-CH"}
```

Or as CSV, with commas and a header:

```csv
user,token,platform,language,topics,attributes.plan
ann,<FCM token>,android,en,news;sport,pro
bob,<FCM token>,ios,de-CH,,
```

- `user`, `platform` and either `token` or `fid` are required. `language`, `time_zone`, `app_version`, `topics` and `attributes` are optional. [The API reference](../../reference/api/#import-devices) has the rules.
- In CSV, `;` separates topics. A column `attributes.plan` has the attribute `plan`, which is always a text there. An empty field counts as missing.
- sous-push finds out which of both formats a file has.

## Import it

The command comes with the server. It needs an [API key](../../reference/configuration/#api-keys) with the permission `users:write`:

```sh
export SOUS_PUSH_API_KEY=<key>
docker run --rm --interactive --env SOUS_PUSH_API_KEY \
  ghcr.io/cookiemonsterdev/sous-push:1.0.0 \
  import - --url https://push.example.com --app shop < devices.csv
```

`-` is the standard input. Without Docker, name the file: `sous-push import devices.csv --url … --app shop`.

| Option | Meaning |
| --- | --- |
| `--url` | Required. The address of your server |
| `--app` | Required. The name of the app |
| `--read-topics` | Also [import the topics](#import-the-topics) that the devices have in Firebase |
| `--from-line` | Go on from this line of the file |

The command sends 1,000 rows at a time, and says how far it is:

```text
998 imported, 0 known, 2 invalid; the next line is 1002
done: 1741 imported, 0 known, 3 invalid
```

**Rows that are not valid do not stop it.** They go to the standard error, with the line, a code and a reason, and never with the address:

```text
line 17: invalid_request: language must be a language tag such as `de-CH`
line 340: malformed_row: the row has 5 fields, but the header has 6
```

**When it stops,** it says with which `--from-line` to go on. If the server is away or busy, the command tries again by itself for about two minutes before that.

**You can import a file again.** A row whose address or device is known changes nothing. So a row never replaces what an app registered in the meantime, and a second run after an error doubles nobody.

## Import the topics

If your backend does not know the topics of its users, sous-push can read them from Firebase with `--read-topics`. It asks for each new device once, so this takes longer. A row can also have `topics` of its own, which are added.

The service account needs the role **Firebase Cloud Messaging API Admin**, which has the right `cloudmessaging.topicSubscriptions.list`. The [guide for Firebase](../../providers/fcm/#create-a-service-account) already asks for this role, but the account that the Firebase console makes does not have the right. Without it, the import stops with `credentials_refused`.

- **Topics belong to the user afterwards,** not to the one device, because the app has another device ID when it registers itself. All devices of the user get the messages of the topic.
- **A device that Firebase does not know any more is not imported.** Its row has the code `device_gone`.
- **A topic has at most 64 bytes here.** A device with a longer one is reported, and not imported.
- **Topics that change after the import** in Firebase do not come here. Import shortly before you change the app, or tell sous-push about each [change](../topics-and-segments/#topics) from then on.

sous-push reads topics with the [FCM HTTP v1 API](https://firebase.google.com/docs/cloud-messaging/manage-topic-subscriptions) only. The older Instance ID API can do it too, but Google has deprecated it and will remove it on September 29, 2027.

## Send through sous-push

Now change your backend, so that it [sends](../sending/) through sous-push instead of Firebase. Do this for one kind of message after the other, and never for the same message in both ways: a phone would show it twice.

The users need no new app for this. Android apps and iPhones get the messages through Firebase as before. The [data of sous-push](../../providers/fcm/#what-google-gets) comes with them.

## Release the new app

The new version of the app [registers itself](../devices/) at each start, with a device ID of its own. This ID is not that of the import, so the phone must be found by its address:

- **The address is the same:** it moves to the new device by itself.
- **The address is another one:** the app names the old one in `replaces`. The imported device is removed, and the phone gets each message once.

### iPhones

An iPhone with an address of Firebase gets its messages through Firebase until its app registers with Apple's own token. In that registration, name the FCM token that the app has had until now:

```json
{
  "platform": "ios",
  "address": { "apns": { "token": "<device token of Apple>", "environment": "production" } },
  "replaces": "<FCM token>"
}
```

- **Send `replaces` in every registration** while the app can still ask Firebase for its token. If the first request gets lost, the next one repairs it.
- **Without `replaces`, the phone gets each message twice:** once from Apple, and once through Firebase. sous-push cannot see that both addresses are the same phone.
- If the backend knows the FCM token of the phone, it can add `replaces` instead of the app.
- Configure [Apple](../../providers/apns/) before you release the app. When all users have the new version, the app does not need Firebase for messages any more.

## Do not import an old file later

sous-push remembers a removed device for the [30 days](../../reference/configuration/#retention) of the retention. In this time, the same file does not bring it back. After that, it would: an iPhone that moved to Apple would get each message twice again, until its app starts. The import also does not know whom you [erased](../devices/#delete-a-user), so take these users out of a file before you import it again.
