---
title: Devices
description: Register the devices of your users, keep them up to date, and handle sign-out, old devices and deleted accounts.
order: 1
---

A device is one installation of your app or site: on a phone, on a computer or in a browser. It belongs to a user, whom you name with the ID that your product already has. Users do not have to be created. Each device has at most one address, which Apple, Firebase or a browser gave to the app.

## Register a device

```sh
curl -X PUT https://push.example.com/v1/apps/shop/users/ann/devices/3f0c8e52-phone \
  -H 'Authorization: Bearer <key>' \
  -H 'Content-Type: application/json' \
  -d '{
    "platform": "ios",
    "address": { "apns": { "token": "<device token>", "environment": "production" } },
    "language": "de-CH",
    "time_zone": "Europe/Zurich",
    "app_version": "2.4.0",
    "attributes": { "plan": "gold" }
  }'
```

The answer is `201` for a new device and `200` for one that was known:

```json
{
  "id": "3f0c8e52-phone",
  "user": "ann",
  "platform": "ios",
  "provider": "apns",
  "registered_at": "2026-12-29T17:50:48.421Z",
  "removed": null
}
```

No answer ever contains the address.

`platform` is `ios`, `macos`, `android` or `web`. `address` has exactly one of these:

| Field | What the app got | Content |
| --- | --- | --- |
| `apns` | A device token of Apple | `token` as hexadecimal digits, and `environment`: `production` or `sandbox` |
| `fcm` | A token or an installation ID of Firebase, on Android or on an Apple device | either `token` or `fid` |
| `web_push` | A subscription of a browser | the result of `subscription.toJSON()` |

- **`environment` has no default.** An app that Xcode installs on a device gets tokens for `sandbox`, an app from TestFlight or the App Store gets them for `production`. A token that is registered for the wrong one only fails when you send something.
- If the app has several keys for Web Push, add the public key that the browser subscribed with as `vapid_key` to `web_push`.
- [iOS and macOS](../../clients/ios-and-macos/), [Android](../../clients/android/), [Web](../../clients/web/) and [React Native and Flutter](../../clients/react-native-and-flutter/) show how the app gets its address.

The other fields are optional: the language and the time zone of the user, the version of the app, and up to 50 `attributes` of your own. sous-push shows them with the device, and does not use them when it sends. [The API reference](../../reference/api/#register-a-device) has the rules for each field.

### The ID of a device

The app chooses it: create a random ID at the first start, and store it with the other data of the app. When Apple, Firebase or the browser later gives the app a new address, the app registers it with the same ID, and the new address replaces the old one. Without a stable ID, one phone would become two devices.

If the app should not make up an ID, send `POST /v1/apps/shop/users/ann/devices` with the same body. sous-push then creates one, such as `dev_01a2c2edf2dc7347899dcd19fa367644`, and returns it. The app has to store it and use `PUT` from then on, because each `POST` creates another device.

An ID belongs to a user. Two users can have a device with the ID `phone`, and those are two devices.

### Register at each start of the app

Register at each start, not only when the address changes. A registration costs little, and it repairs what went wrong before: a request that was lost, or a device that was removed in the meantime.

**A request replaces everything that was known about the device.** A field that is missing is deleted, so always send all of them.

## Let the app register itself

The device can be registered in two ways:

- **Through your backend.** The app sends its address to your backend, and your backend registers it with its API key. This needs no setting. Never put the API key into an app.
- **Directly.** The app sends its address to `/v1/client/devices`, with a token that your backend signed for the user who is signed in. Your backend does not have to pass anything on, but the app must be able to reach sous-push.

For the second way, give the app a secret in the [configuration](../../reference/configuration/). Pages in a browser also need their address there:

```toml
[shop]
client_secrets = ["<at least 32 random bytes>"]
client_origins = ["https://shop.example"]
```

[Client tokens](../../reference/api/#client-tokens) shows how your backend signs a token. The app then registers itself. The path has no app and no user, because the token names both:

```http
PUT /v1/client/devices/3f0c8e52-phone
Authorization: Bearer <token>
Content-Type: application/json
```

A token without the claim `can` allows only one thing: registering and removing devices of its user. No token can send a message. It should end soon, because nobody can call it back. The app asks your backend for a new one when it needs one.

## When the user changes

- **Sign-in:** register the device for the new user. If the address belonged to another user before, it is taken away from that one, so messages for the previous user no longer reach this phone.
- **Sign-out:** remove the device while the app still can. Otherwise, messages for this user keep appearing on a device where nobody is signed in:

```sh
curl -X DELETE https://push.example.com/v1/apps/shop/users/ann/devices/3f0c8e52-phone \
  -H 'Authorization: Bearer <key>'
```

The answer is `204`, and `404` if the user has no such device. The app can do the same with `DELETE /v1/client/devices/<device>`.

## How devices are removed

sous-push cleans up by itself. A removed device keeps its ID and the [reason](../../reference/reasons/#reasons-why-a-device-was-removed), and loses its address. Often the app was deleted, so the provider said that the address no longer exists, or another user signed in on the same device.

- **Only a clear answer of a provider removes a device.** If the provider calls an address invalid, that can also mean a wrong key or a wrong environment. The device stays, its message fails with a reason such as `address_invalid`, and many of them raise an [alert](../webhooks/).
- If the device registered again after the time for which the provider reports it as gone, it stays.
- A removed device comes back with its next registration.
- The [webhook](../webhooks/) `device.removed` tells your backend. You do not need it to keep the list clean.
- A removed device is listed until [`SOUS_PUSH_RETENTION_DAYS`](../../reference/configuration/#retention) have passed, 30 by default.

## See the devices of a user

```sh
curl https://push.example.com/v1/apps/shop/users/finn -H 'Authorization: Bearer <key>'
```

```json
{
  "user": "finn",
  "devices": [
    {
      "id": "phone-1",
      "user": "finn",
      "platform": "ios",
      "provider": "apns",
      "registered_at": "2026-12-29T17:54:23.515Z",
      "removed": {
        "at": "2026-12-29T17:54:48.214Z",
        "reason": {
          "code": "device_gone",
          "sentence": "The provider says that this address no longer exists, so the device was removed.",
          "remedy": "Nothing. The app registers again when it is opened."
        }
      },
      "created_at": "2026-12-29T17:54:23.515Z",
      "language": null,
      "time_zone": null,
      "app_version": null,
      "attributes": null
    }
  ]
}
```

A user of whom sous-push knows nothing has an empty list, not an error.

## Delete a user

```sh
curl -X DELETE https://push.example.com/v1/apps/shop/users/ann -H 'Authorization: Bearer <key>'
```

This needs the permission `users:erase`. The answer is `202` with `{"status":"erasing"}`. The devices are gone at once, so nothing more is sent to this user. The records of old messages follow [later](../../reference/api/#erase-a-user), which can take a day and longer. The event [`user.erased`](../webhooks/#events) says when nothing is left.

Stop signing [client tokens](../../reference/api/#client-tokens) for the user first. A device that registers before the event is deleted with it. A token that is still valid can register a device again after the event, so keep tokens short.

## Move devices from another system

For Firebase, there is an import. [Moving from Firebase](../moving-from-firebase/) shows it.

From other systems, register each address that you have for its user, with an ID that you make up. Send the requests in parallel, and sous-push stores them together.

The app does not know these IDs, and registers with its own ID later. If the address is still the same, it moves to that device by itself. If the address has changed since, the app names the old one in `replaces`:

```json
{
  "platform": "android",
  "address": { "fcm": { "token": "<new token>" } },
  "replaces": "<old token>"
}
```

`replaces` is the token, the installation ID or the endpoint that the app used before. The device that had it is removed, so the phone does not get each message twice.
